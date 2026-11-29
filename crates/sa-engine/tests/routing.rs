mod common;

use common::*;
use futures::future::BoxFuture;
use sa_engine::services::{FsSnapshotter, Snapshotter};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};

fn catalog() -> Value {
    let mut value = t1_catalog();
    value["providers"][0]["models"] = json!([
        {"id":"default", "reasoningEfforts":["low","high"], "defaultReasoningEffort":"low"},
        {"id":"review", "reasoningEfforts":["low","high"]},
        {"id":"plain"}
    ]);
    value
}

fn option_catalog() -> Value {
    use sa_engine::adapter::{OptionDescriptor, OptionKind};
    let mut catalog = catalog();
    let tier = OptionDescriptor {
        key: "tier".into(),
        label: "Tier".into(),
        kind: OptionKind::Select { values: Some(vec!["fast".into()]), default: None },
    };
    catalog["fixture_options"] = json!([
        &tier,
        OptionDescriptor { key: "old_tier".into(), ..tier.clone() },
        OptionDescriptor { key: "switch".into(), label: "Switch".into(), kind: OptionKind::Bool { default: false, can_enable: Some(true) } }
    ]);
    catalog
}

fn service_tier(values: Value) -> Value {
    json!([{"key":"serviceTier","label":"Service tier","kind":{"Select":{"values":values,"default":null}}}])
}

fn tier_catalog() -> Value {
    let mut catalog = catalog();
    catalog["fixture_options"] = service_tier(Value::Null);
    catalog["fixture_options_by_model"] = json!({
        "default": service_tier(json!(["priority"])),
        "review": service_tier(json!(["flex"])),
        "plain": []
    });
    for index in 0..3 {
        let id = catalog["providers"][0]["models"][index]["id"].as_str().unwrap();
        let options = catalog["fixture_options_by_model"][id].clone();
        catalog["providers"][0]["models"][index]["fixture_options"] = options;
    }
    catalog
}

fn priority_route() -> Value {
    let mut pick = route("default", "low");
    pick["options"] = json!({"serviceTier":"priority"});
    pick
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_priority_probes_a_cold_adapter_even_with_a_cached_engine_catalog() {
    let mut fx = Fx::new(script(|_| async { Ok("verified".into()) }), tier_catalog());
    let pick = priority_route();
    let route: sa_engine::adapter::Route = serde_json::from_value(pick.clone()).unwrap();
    for invalid in [json!({"serviceTier":true}), json!({"undeclared":true})] {
        let mut malformed = pick.clone();
        malformed["options"] = invalid;
        let mut params = fx.params();
        params.selections = Some(json!({"codex":malformed}));
        assert!(fx.engine.create(params).await.is_err());
        assert_eq!(json!(fx.engine.capabilities("codex", Some(&route)).options), service_tier(Value::Null));
    }
    fx.engine.request_catalog("codex", true).await.unwrap();
    fx.restart(quiet()).await;
    let options = || json!(fx.engine.capabilities("codex", Some(&route)).options);
    assert_eq!(options(), service_tier(Value::Null));
    let mut params = fx.params();
    params.selections = Some(json!({"codex":pick}));
    fx.engine.create(params).await.unwrap();
    assert_eq!(options(), service_tier(json!(["priority"])));
    let rows = fx.all("SELECT agent_routes FROM tickets");
    let saved: Value = serde_json::from_str(rows[0]["agent_routes"].as_str().unwrap()).unwrap();
    assert_eq!(saved["codex"], pick);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_priority_is_checked_against_the_result_of_discovery() {
    let mut catalog = tier_catalog();
    // A stale, known value list must not reject the request before discovery.
    catalog["fixture_options"] = service_tier(json!(["old"]));
    let fx = Fx::new(script(|_| async { Ok("verified".into()) }), catalog);
    let mut params = fx.params();
    params.selections = Some(json!({"codex":priority_route()}));
    fx.engine.create(params).await.unwrap();

    for (values, allowed) in [(json!(["flex"]), false), (Value::Null, true)] {
        let mut next = tier_catalog();
        next["fixture_options_by_model"]["default"] = service_tier(values);
        let fx = Fx::new(script(|_| async { Ok("verified".into()) }), next);
        let mut params = fx.params();
        params.selections = Some(json!({"codex":priority_route()}));
        let result = fx.engine.create(params).await;
        if allowed {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().downcast_ref::<sa_engine::adapter::RouteOptionError>(),
                Some(&sa_engine::adapter::RouteOptionError::DisallowedValue("serviceTier".into())));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stored_priority_survives_eviction_until_confirmed_unsupported() {
    let mut fx = Fx::new(script(|_| async { Ok("verified".into()) }), tier_catalog());
    let pick = priority_route();
    let mut params = fx.params();
    params.selections = Some(json!({"codex":pick}));
    let ticket = fx.begin(params).await;
    fx.finish(ticket, "done").await;
    fx.restart(quiet()).await;
    let route: sa_engine::adapter::Route = serde_json::from_value(pick.clone()).unwrap();
    assert_eq!(json!(fx.engine.capabilities("codex", Some(&route)).options), service_tier(Value::Null));
    fx.engine.follow(ticket, "cold resume", false).unwrap();
    fx.engine.start().unwrap();
    fx.finish(ticket, "done").await;
    let bound = || {
        let rows = fx.all("SELECT route FROM native_routes");
        serde_json::from_str::<Value>(rows[0]["route"].as_str().unwrap()).unwrap()
    };
    assert_eq!(bound(), pick);
    assert_eq!(fx.shared.calls(|call| Some(json!(call.req.route.options))).last(), Some(&pick["options"]));
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='route.options_ignored'"), 0);

    let mut updated = tier_catalog();
    updated["fixture_options_by_model"]["default"] = service_tier(json!(["flex"]));
    fx.shared.set_catalog(catalog_of(updated));
    fx.engine.request_catalog("codex", true).await.unwrap();
    fx.engine.follow(ticket, "confirmed change", false).unwrap();
    fx.finish(ticket, "done").await;
    assert!(bound().get("options").is_none());
    assert_eq!(payloads(&fx, "SELECT payload FROM events WHERE kind='route.options_ignored'"),
        [json!({"agent":"codex","keys":["serviceTier"]})]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inherited_priority_survives_an_unknown_model_capability() {
    let fx = Fx::new(script(|_| async { Ok("verified".into()) }), tier_catalog());
    let defaults = json!({"codex":priority_route()});
    fx.engine.db().tx(|q| {
        q.run("INSERT OR REPLACE INTO route_defaults(singleton,routes) VALUES(1,?)", &[&defaults.to_string()])?;
        Ok(())
    }).unwrap();
    fx.engine.create(fx.params()).await.unwrap();
    let rows = fx.all("SELECT agent_routes FROM tickets");
    assert_eq!(serde_json::from_str::<Value>(rows[0]["agent_routes"].as_str().unwrap()).unwrap(), defaults);
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='route.options_ignored'"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lead_sees_each_models_tiers_and_cannot_send_a_tier_from_another_model() {
    let mut fx = Fx::new(script(|ctx| async move {
        if ctx.depth() == 0 && ctx.turn() == 1 {
            let menu = &ctx.packet["delegate_models"]["deepseek"];
            assert!(menu.get("options").is_none());
            assert_eq!(menu["options_by_model"], json!({
                "default":service_tier(json!(["priority"])), "review":service_tier(json!(["flex"]))
            }));
            return Ok([
                send(json!({"id":"wrong","model":"review","options":{"serviceTier":"priority"}})),
                send(json!({"id":"right","model":"review","options":{"serviceTier":"flex"}})),
            ].join("\n"));
        }
        Ok("verified".into())
    }), tier_catalog());
    fx.engine.request_catalog("deepseek", true).await.unwrap();
    fx.restart(quiet()).await;
    let ticket = fx.begin(fx.params()).await;
    fx.finish(ticket, "done").await;
    assert_eq!(fx.shared.calls(|c| (c.name == "deepseek").then(|| json!(c.req.route.options))),
        [json!({"serviceTier":"flex"})]);
    let rejections = payloads(&fx, "SELECT payload FROM events WHERE kind='protocol.rejected'");
    assert_eq!(rejections.len(), 1);
    assert!(rejections[0]["reason"].as_str().unwrap().contains("serviceTier"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selection_rejects_invalid_options_before_creating_a_ticket() {
    use sa_engine::adapter::RouteOptionError;
    let fx = Fx::new(script(|_| async { Ok("verified".into()) }), option_catalog());
    for (options, expected) in [
        (json!({"obsolete":true}), RouteOptionError::Unknown("obsolete".into())),
        (json!({"tier":true}), RouteOptionError::WrongType("tier".into())),
        (json!({"tier":"other"}), RouteOptionError::DisallowedValue("tier".into())),
    ] {
        let mut pick = route("default", "low");
        pick["options"] = options;
        let mut params = fx.params();
        params.selections = Some(json!({"codex":pick}));
        let error = fx.engine.create(params).await.unwrap_err();
        assert_eq!(error.downcast_ref::<RouteOptionError>(), Some(&expected));
    }
    assert_eq!(fx.int("SELECT count(*) FROM tickets"), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inherited_stale_options_are_dropped_with_one_ticket_warning() {
    let fx = Fx::new(script(|_| async { Ok("verified".into()) }), option_catalog());
    let mut pick = route("default", "low");
    pick["options"] = json!({"retired":true, "old_tier":"removed", "tier":"fast"});
    fx.engine.db().tx(|q| {
        q.run("INSERT OR REPLACE INTO route_defaults(singleton,routes) VALUES(1,?)",
            &[&json!({"codex":pick}).to_string()])?;
        Ok(())
    }).unwrap();
    let ticket = fx.engine.create(fx.params()).await.unwrap();
    let rows = fx.all(&format!("SELECT agent_routes FROM tickets WHERE id={ticket}"));
    let routes: Value = serde_json::from_str(rows[0]["agent_routes"].as_str().unwrap()).unwrap();
    pick["options"] = json!({"tier":"fast"});
    assert_eq!(routes, json!({"codex":pick}));
    assert_eq!(payloads(&fx, &format!("SELECT payload FROM events WHERE ticket={ticket} AND kind='route.options_ignored'")),
        [json!({"agent":"codex","keys":["old_tier","retired"]})]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reopening_a_bound_route_drops_stale_options_with_one_warning() {
    let mut fx = Fx::new(script(|ctx| async move {
        assert_eq!(json!(ctx.req.route.options), json!({"tier":"fast"}));
        Ok("verified".into())
    }), option_catalog());
    let mut pick = route("default", "low");
    pick["options"] = json!({"tier":"fast"});
    let mut params = fx.params();
    params.selections = Some(json!({"codex": pick}));
    let ticket = fx.begin(params).await;
    fx.finish(ticket, "done").await;
    pick["options"]["retired"] = json!(true);
    pick["options"]["old_tier"] = json!("retired-value");
    pick["options"]["switch"] = json!("true");
    fx.engine.db().tx(|q| {
        q.run("UPDATE native_routes SET route=? WHERE job=(SELECT id FROM jobs WHERE ticket=? AND parent IS NULL)",
            &[&pick.to_string(), &ticket])?;
        Ok(())
    }).unwrap();
    fx.restart(quiet()).await;
    fx.engine.follow(ticket, "再核对一次", false).unwrap();
    fx.engine.start().unwrap();
    fx.finish(ticket, "done").await;
    assert_eq!(payloads(&fx, "SELECT payload FROM events WHERE kind='route.options_ignored'"),
        [json!({"agent":"codex","keys":["old_tier","retired","switch"]})]);
    let saved = fx.all("SELECT route FROM native_routes");
    let saved: Value = serde_json::from_str(saved[0]["route"].as_str().unwrap()).unwrap();
    assert_eq!(saved["options"], json!({"tier":"fast"}));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn option_only_dispatch_checks_the_recipient_and_replay_identity() {
    let fx = Fx::new(script(|ctx| async move {
        if ctx.depth() == 0 && ctx.turn() == 1 {
            let command = send(json!({"options":{"tier":"fast"}}));
            return Ok([send(json!({"id":"invalid","options":{"tier":false}})),
                command.clone(), command, send(json!({"model":"default","options":{}}))].join("\n"));
        }
        if ctx.depth() == 1 {
            assert_eq!(ctx.req.route.options.get("tier"), Some(&json!("fast")));
        }
        Ok("verified".into())
    }), option_catalog());
    let ticket = fx.begin(fx.params()).await;
    fx.finish(ticket, "done").await;
    assert_eq!(fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"), 1);
    let rejected = payloads(&fx, "SELECT payload FROM events WHERE kind='protocol.rejected' ORDER BY seq");
    assert_eq!(rejected.len(), 2);
    assert!(rejected[0]["reason"].as_str().unwrap().contains("类型"));
    assert!(rejected[1]["reason"].as_str().unwrap().contains("同一消息 ID"));
}

fn route(model: &str, effort: &str) -> Value {
    json!({"provider":"test-local", "model":model, "mode":"cli", "reasoning_effort":effort})
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collaborator_effort_survives_replay_and_reopen_while_lead_stays_fixed() {
    for explicit_model in [true, false] {
        let mut fx = Fx::new(
            script(move |c| async move {
                if c.depth() == 0 {
                    assert_eq!(c.req.route.model, "default");
                    assert_eq!(c.req.route.reasoning_effort.as_deref(), Some("low"));
                    if c.turn() == 1 {
                        let mut fields = json!({"reasoning_effort":"high"});
                        if explicit_model {
                            fields["model"] = json!("review");
                        }
                        let command = send(fields);
                        return Ok(format!("{command}\n{command}"));
                    }
                } else {
                    assert_eq!(c.req.route.model, "review");
                    assert_eq!(c.req.route.reasoning_effort.as_deref(), Some("high"));
                    assert_eq!(c.packet["allow_lead_routing"], json!(false));
                }
                Ok("verified".into())
            }),
            catalog(),
        );
        let mut params = fx.params();
        params.selections =
            Some(json!({"codex":route("default", "low"), "deepseek":route("review", "low")}));
        let ticket = fx.begin(params).await;
        fx.finish(ticket, "done").await;
        assert_eq!(
            fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"),
            1
        );
        let stored = fx.all("SELECT route_override FROM jobs WHERE parent IS NOT NULL");
        let selected: Value =
            serde_json::from_str(stored[0]["route_override"].as_str().unwrap()).unwrap();
        assert_eq!(selected, route("review", "high"));
        fx.restart(quiet()).await;
        fx.engine.follow(ticket, "继续核对", false).unwrap();
        fx.engine.start().unwrap();
        fx.finish(ticket, "done").await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn manual_collaborator_selection_is_used_without_overrides() {
    let fx = Fx::new(
        script(|c| async move {
            if c.depth() == 0 && c.turn() == 1 {
                assert_eq!(c.packet["allow_lead_routing"], json!(false));
                return Ok(send(json!({})));
            }
            if c.depth() > 0 {
                assert_eq!(c.req.route.model, "review");
                assert_eq!(c.req.route.reasoning_effort.as_deref(), Some("high"));
            }
            Ok("verified".into())
        }),
        catalog(),
    );
    let mut params = fx.params();
    params.allow_lead_routing = Some(false);
    params.selections = Some(json!({"deepseek":route("review", "high")}));
    let ticket = fx.begin(params).await;
    fx.finish(ticket, "done").await;
    assert_eq!(fx.shared.count(|c| c.packet["depth"] == 1), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unsupported_effort_and_changed_replay_are_rejected() {
    for fields in [
        json!({"model":"plain", "reasoning_effort":"high"}),
        json!({"model":"review", "reasoning_effort":"max"}),
        json!({"model":"review", "reasoning_effort":null}),
    ] {
        let expected = send(fields.clone());
        let fx = Fx::new(
            script(move |_| {
                let command = send(fields.clone());
                async move { Ok(command) }
            }),
            catalog(),
        );
        let ticket = fx.begin(fx.params()).await;
        fx.finish(ticket, "done").await;
        assert_eq!(fx.int("SELECT count(*) FROM jobs"), 1);
        assert_eq!(fx.engine.root(ticket).unwrap()["result"], expected);
        let receipts = payloads(&fx, "SELECT payload FROM events WHERE kind='protocol.rejected'");
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0]["executed"], false);
        assert!(
            receipts[0]["reason"]
                .as_str()
                .unwrap()
                .contains("思考强度")
        );
    }
    let fx = Fx::new(
        script(|c| async move {
            if c.depth() == 0 && c.turn() == 1 {
                return Ok([
                    send(json!({"model":"review", "reasoning_effort":"low"})),
                    send(json!({"model":"review", "reasoning_effort":"high"})),
                ]
                .join("\n"));
            }
            Ok("verified".into())
        }),
        catalog(),
    );
    let ticket = fx.begin(fx.params()).await;
    fx.finish(ticket, "done").await;
    assert_eq!(
        fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"),
        1
    );
    assert!(
        payloads(&fx, "SELECT payload FROM events WHERE kind='protocol.rejected'")[0]["reason"]
            .as_str()
            .unwrap()
            .contains("同一消息 ID")
    );
    let first_reply = &payloads(&fx, "SELECT payload FROM events WHERE kind='reply' AND job=(SELECT id FROM jobs WHERE parent IS NULL) ORDER BY seq")[0];
    assert_eq!(first_reply["text"], [
        send(json!({"model":"review", "reasoning_effort":"low"})),
        send(json!({"model":"review", "reasoning_effort":"high"})),
    ].join("\n"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn collaborator_cannot_select_a_grandchild_effort() {
    let fx = Fx::new(
        script(|c| async move {
            if c.turn() == 1 && c.depth() == 0 {
                return Ok(send(json!({})));
            }
            if c.depth() == 1 {
                return Ok(send(json!({"to":"claude", "reasoning_effort":"high"})));
            }
            Ok("reviewed result and rejection".into())
        }),
        catalog(),
    );
    let ticket = fx.begin(fx.params()).await;
    fx.finish(ticket, "done").await;
    assert_eq!(fx.int("SELECT count(*) FROM jobs WHERE depth=2"), 0);
    assert_eq!(
        fx.all("SELECT result FROM jobs WHERE depth=1")[0]["result"],
        send(json!({"to":"claude", "reasoning_effort":"high"})),
    );
    assert!(
        payloads(&fx, "SELECT payload FROM events WHERE kind='protocol.rejected'")[0]["reason"]
            .as_str()
            .unwrap()
            .contains("当前获授权的主控")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_policy_changes_apply_to_new_dispatches_and_persist() {
    for initial in [true, false] {
        let entered = Gate::new();
        let release = Gate::new();
        let (started, wait) = (entered.clone(), release.clone());
        let mut fx = Fx::new(
            script(move |c| {
                let (started, wait) = (started.clone(), wait.clone());
                async move {
                    if c.depth() == 0 && c.turn() == 1 {
                        assert_eq!(c.packet["allow_lead_routing"], json!(initial));
                        started.open();
                        wait.wait().await;
                        return Ok(send(json!({"model":"review", "reasoning_effort":"high"})));
                    }
                    Ok("verified".into())
                }
            }),
            catalog(),
        );
        let mut params = fx.params();
        params.allow_lead_routing = Some(initial);
        let ticket = fx.begin(params).await;
        tokio::time::timeout(Duration::from_secs(5), entered.wait())
            .await
            .unwrap();
        fx.engine.set_lead_routing(ticket, !initial).unwrap();
        fx.engine.set_lead_routing(ticket, !initial).unwrap();
        release.open();
        fx.finish(ticket, "done").await;
        assert_eq!(
            fx.int("SELECT count(*) FROM jobs WHERE parent IS NOT NULL"),
            i64::from(!initial)
        );
        assert_eq!(
            fx.int("SELECT count(*) FROM events WHERE kind='lead_routing.changed'"),
            1
        );
        assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='protocol.rejected'"), i64::from(initial));
        if initial {
            assert_eq!(fx.engine.root(ticket).unwrap()["result"], send(json!({"model":"review", "reasoning_effort":"high"})));
        }
        fx.restart(quiet()).await;
        assert_eq!(
            fx.int("SELECT allow_lead_routing FROM tickets"),
            i64::from(!initial)
        );
        // A host can roll policy and route settings back as one transaction.
        let result: anyhow::Result<()> = fx.engine.db().tx(|q| {
            q.set_lead_routing(ticket, initial)?;
            anyhow::bail!("synthetic route-save failure");
        });
        assert!(result.is_err());
        assert_eq!(
            fx.int("SELECT allow_lead_routing FROM tickets"),
            i64::from(!initial)
        );
        assert_eq!(
            fx.int("SELECT count(*) FROM events WHERE kind='lead_routing.changed'"),
            1
        );
    }
}

struct PausedSnapshot {
    entered: Gate,
    release: Gate,
}

impl Snapshotter for PausedSnapshot {
    fn snapshot(
        &self,
        project: PathBuf,
        names: Vec<String>,
        directory: PathBuf,
    ) -> BoxFuture<'static, anyhow::Result<Value>> {
        let (entered, release) = (self.entered.clone(), self.release.clone());
        Box::pin(async move {
            entered.open();
            release.wait().await;
            FsSnapshotter.snapshot(project, names, directory).await
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn revoking_policy_during_attachment_snapshot_prevents_commit() {
    let entered = Gate::new();
    let release = Gate::new();
    let mut opts = quiet();
    opts.snapshotter = Arc::new(PausedSnapshot {
        entered: entered.clone(),
        release: release.clone(),
    });
    let fx = Fx::with(
        script(|_| async {
            Ok(send(
                json!({"model":"review", "reasoning_effort":"high", "files":["context.txt"]}),
            ))
        }),
        catalog(),
        opts,
    );
    std::fs::write(fx.project.join("context.txt"), b"immutable context").unwrap();
    let ticket = fx.begin(fx.params()).await;
    tokio::time::timeout(Duration::from_secs(5), entered.wait())
        .await
        .unwrap();
    fx.engine.set_lead_routing(ticket, false).unwrap();
    release.open();
    fx.finish(ticket, "done").await;
    assert_eq!(fx.int("SELECT count(*) FROM jobs"), 1);
    assert_eq!(fx.int("SELECT count(*) FROM job_files"), 0);
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='send'"), 0);
    assert_eq!(fx.int("SELECT count(*) FROM events WHERE kind='protocol.rejected'"), 1);
    assert_eq!(fx.engine.root(ticket).unwrap()["result"], send(
        json!({"model":"review", "reasoning_effort":"high", "files":["context.txt"]}),
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn selected_routes_missing_from_the_catalog_reject_ticket_creation() {
    let fx = Fx::new(script(|_| async move { Ok("verified".into()) }), catalog());
    for (selection, fragment) in [
        (json!({"deepseek": route("gone", "low")}), "不在当前模型目录中"),
        (json!({"deepseek": route("plain", "high")}), "思考强度"),
    ] {
        let mut params = fx.params();
        params.selections = Some(selection);
        let error = fx.engine.create(params).await.unwrap_err().to_string();
        assert!(error.contains(fragment), "{error}");
    }
    assert_eq!(fx.int("SELECT count(*) FROM tickets"), 0);
    let mut params = fx.params();
    params.selections = Some(json!({"deepseek": route("review", "high")}));
    assert!(fx.engine.create(params).await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn grandchild_uses_the_ticket_route_of_its_own_harness() {
    let fx = Fx::new(
        script(|c| async move {
            match c.depth() {
                0 if c.turn() == 1 => Ok(send(json!({"id":"impl","to":"codex","body":"implement","write":true}))),
                1 if c.turn() == 1 => {
                    assert_eq!(c.req.route.model, "default");
                    Ok(send(json!({"id":"review","to":"deepseek","body":"review","write":false})))
                }
                2 => {
                    assert_eq!(c.req.route.model, "review");
                    assert_eq!(c.req.route.reasoning_effort.as_deref(), Some("high"));
                    Ok("reviewed".into())
                }
                _ => Ok("done".into()),
            }
        }),
        catalog(),
    );
    for args in [&["init", "-q"][..], &["config", "user.email", "f@localhost"], &["config", "user.name", "F"]] {
        assert!(std::process::Command::new("git").args(args).current_dir(&fx.project).status().unwrap().success());
    }
    std::fs::write(fx.project.join("base.txt"), "base").unwrap();
    for args in [&["add", "."][..], &["commit", "-qm", "base"]] {
        assert!(std::process::Command::new("git").args(args).current_dir(&fx.project).status().unwrap().success());
    }
    let mut params = fx.params().profile("auto");
    params.selections = Some(json!({"codex":route("default","low"), "deepseek":route("review","high")}));
    let ticket = fx.create(params).await;
    fx.engine.set_isolated_writers(ticket, true).unwrap();
    fx.engine.start().unwrap();
    fx.until(|| fx.int("SELECT count(*) FROM jobs WHERE depth=2 AND state IN ('done','failed','partial','cancelled')") == 1).await;
    let rows = fx.all("SELECT state,result FROM jobs WHERE depth=2");
    assert_eq!(rows[0]["state"], "done", "{rows:?}");
    let _ = ticket;
}
