use super::*;
use sa_engine::engine::Turn;
use std::sync::{LazyLock, Weak};

#[derive(Clone)]
pub(super) struct GrantedTurn {
    pub caller: Grantee,
    pub turn: Option<Weak<Turn>>,
    pub revoked: CancellationToken,
}

pub(super) fn tools() -> &'static [Tool] {
    static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("orchestration_tools.json")).expect("valid orchestration tool schemas")
    });
    &TOOLS
}

pub(super) fn recognizes(name: &str) -> bool {
    tools().iter().any(|tool| tool.name == name)
}

fn validator(schema: &Value) -> Result<jsonschema::Validator> {
    jsonschema::validator_for(schema).map_err(|error| anyhow!("[invalid] {error}"))
}

fn validate(check: &jsonschema::Validator, value: &Value) -> Result<()> {
    let errors: Vec<_> = check.iter_errors(value).take(16).map(|e| e.to_string()).collect();
    ensure!(errors.is_empty(), "[invalid] {}", errors.join("; "));
    Ok(())
}

fn validate_args(name: &str, args: &Value) -> Result<()> {
    static CHECKS: LazyLock<HashMap<String, jsonschema::Validator>> = LazyLock::new(|| {
        tools()
            .iter()
            .map(|tool| {
                let schema = Value::Object((*tool.input_schema).clone());
                (tool.name.to_string(), validator(&schema).expect("valid input schema"))
            })
            .collect()
    });
    validate(&CHECKS[name], args)?;
    if let Some(schema) = args.get("output_schema") {
        let _ = validator(schema)?;
    }
    Ok(())
}

impl Handler {
    pub(super) async fn orchestrate(
        &self,
        grant: &GrantedTurn,
        name: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let turn = grant
            .turn
            .as_ref()
            .and_then(Weak::upgrade)
            .ok_or_else(|| anyhow!("[forbidden] inactive turn"))?;
        let caller = &grant.caller;
        let outcome = async {
            ensure!(self.0.db.with(|q| q.live(caller.who()))?, "[forbidden] inactive turn");
            validate_args(name, args)?;
            let mut out = if name == "submit_output" {
                self.submit_output(grant, &args["payload"])?
            } else {
                let key = format!("bus-{}", uuid::Uuid::new_v4().simple());
                tokio::select! {
                    biased;
                    _ = grant.revoked.cancelled() => return Err(anyhow!("[forbidden] grant revoked")),
                    _ = cancel.cancelled() => return Err(anyhow!("[conflict] call cancelled")),
                    result = turn.orchestrate(name,args,&key,cancel) => result?,
                }
            };
            self.0.db.with(|q| {
                out["unread"] = json!(unread(q, caller)?);
                if out.get("next").is_none() && q.pending_children(caller.job)? {
                    out["next"] =
                        json!("End the turn when your independent work is finished. Completion wakes this task.");
                }
                Ok(())
            })?;
            Ok(out)
        }
        .await;
        outcome.map_err(sa_engine::dispatch::bus_error)
    }

    fn submit_output(&self, grant: &GrantedTurn, payload: &Value) -> Result<Value> {
        let caller = &grant.caller;
        let contract = self
            .0
            .db
            .with(|q| q.one("SELECT schema FROM bus_outputs WHERE job=?", &[&caller.job]))?
            .ok_or_else(|| anyhow!("[forbidden] no assigned output schema"))?;
        let schema = serde_json::from_str(str_of(&contract, "schema"))?;
        validate(&validator(&schema)?, payload)?;
        self.0.db.tx(|q| {
            ensure!(!grant.revoked.is_cancelled(), "[forbidden] grant revoked");
            ensure!(q.live(caller.who())?, "[forbidden] inactive turn");
            q.run(
                "UPDATE bus_outputs SET turn=?,payload=? WHERE job=?",
                &[&caller.turn, &payload.to_string(), &caller.job],
            )?;
            q.run("INSERT INTO job_outcomes(job,turn,payload) VALUES(?1,?2,json_object('payload',json(?3)))
                ON CONFLICT(job) DO UPDATE SET turn=excluded.turn,payload=CASE
                  WHEN job_outcomes.turn=excluded.turn THEN json_set(job_outcomes.payload,'$.payload',json(?3))
                  ELSE excluded.payload END", &[&caller.job,&caller.turn,&payload.to_string()])?;
            Ok(json!({"accepted":true,"next":"Finish this turn to deliver the validated output."}))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_published_contract_accepts_valid_arguments_and_rejects_invalid_ones() {
        for (tool, good, bad) in [
            ("capabilities", json!({"search":"codex"}), json!({"search":1})),
            (
                "delegate",
                json!({"to":"claude","body":"work","mode":"wait","wait_seconds":45}),
                json!({"to":"claude","body":"work","wait_seconds":46}),
            ),
            ("continue_task", json!({"job":2,"body":"retry"}), json!({"job":2})),
            ("cancel_task", json!({"job":2}), json!({"job":0})),
            (
                "read_task",
                json!({"job":2,"view":"activity","max_chars":32000}),
                json!({"job":2,"cursor":-1}),
            ),
            (
                "background_wait",
                json!({"jobs":[2,3],"waiting":true}),
                json!({"jobs":[0],"waiting":true}),
            ),
            ("submit_output", json!({"payload":null}), json!({})),
        ] {
            validate_args(tool, &good).unwrap();
            assert!(validate_args(tool, &bad).is_err(), "{tool}");
            let mut extra = good;
            extra["unexpected"] = json!(true);
            assert!(validate_args(tool, &extra).is_err(), "{tool}");
        }
        assert!(
            validate_args(
                "delegate",
                &json!({"to":"claude","body":"work","client_request_id":"x".repeat(97)})
            )
            .is_err()
        );
    }
}
