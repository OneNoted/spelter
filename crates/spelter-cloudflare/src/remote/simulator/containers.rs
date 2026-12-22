//! Container applications, their rollouts and the image registry, as they
//! answered on the live account. A rollout that completes gives the
//! application its target configuration, and a later one replaces it.

use serde_json::{Value, json};
use spelter_image::testing::StandIn;
use wiremock::ResponseTemplate;

use super::ok;

const HOST: &str = "registry.cloudflare.com/";

#[derive(Default)]
pub struct Containers {
    pub applications: Vec<Value>,
    /// Of every application, oldest first.
    pub rollouts: Vec<Value>,
    pub registry: StandIn,
    /// How many reads of a rollout show it under way. `None` for all.
    pub reads: Option<u32>,
    /// The status the next rollout ends in instead of `completed`, and why.
    pub ends: Option<(&'static str, &'static str)>,
    /// How many containers of each application run.
    pub running: u32,
    /// Every list of rollouts is refused.
    pub hides_rollouts: bool,
}

fn said(status: u16, code: u64, message: &str) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_json(json!({
        "success": false, "messages": [], "result": null,
        "errors": [{"code": code, "message": message}],
    }))
}

fn created(result: &Value) -> ResponseTemplate {
    ResponseTemplate::new(201)
        .set_body_json(json!({"success": true, "errors": [], "messages": [], "result": result}))
}

fn sized(configuration: &Value) -> Value {
    let (vcpu, memory, disk) = match configuration["instance_type"].as_str().unwrap() {
        "lite" => (0.0625, 256, 2000),
        "basic" => (0.25, 1024, 4000),
        "standard-1" => (0.5, 4096, 8000),
        kind => panic!("no size for {kind}"),
    };
    json!({
        "image": configuration["image"], "vcpu": vcpu, "memory_mib": memory,
        "disk": {"size_mb": disk}, "runtime": "firecracker",
    })
}

impl Containers {
    fn check_image(&self, configuration: &Value) {
        let image = configuration["image"].as_str().unwrap();
        let Some(ours) = image.strip_prefix(HOST) else {
            return;
        };
        let (repository, digest) = ours.split_once('@').unwrap();
        assert!(
            self.registry.holds(repository, digest),
            "{image} was not pushed"
        );
    }

    /// `path` is what follows `containers/applications`.
    pub(super) fn respond(
        &mut self,
        method: &str,
        path: &[&str],
        body: &Value,
        enabled: impl Fn(&str) -> bool,
        id: String,
        now: String,
    ) -> ResponseTemplate {
        let at = |id: &str| self.applications.iter().position(|a| a["id"] == id);
        let uuid = format!("c0ffee00-0000-4000-8000-{id}");
        let missing = |id: &str| said(404, 1609, &format!("Container application not found: {id}"));
        match (method, path) {
            ("GET", []) => ok(json!(self.applications)),
            ("POST", []) => {
                let namespace = &body["durable_objects"]["namespace_id"];
                if !enabled(namespace.as_str().unwrap()) {
                    let error = json!({"error": "DURABLE_OBJECT_NOT_CONTAINER_ENABLED"});
                    return said(400, 1607, &error.to_string());
                }
                let holds = |a: &&Value| a["durable_objects"]["namespace_id"] == *namespace;
                if let Some(held) = self.applications.iter().find(holds) {
                    let details = json!({"name": held["name"], "id": held["id"]});
                    let error = json!({"error": "DURABLE_OBJECT_ALREADY_HAS_APPLICATION", "details": details});
                    return said(400, 1608, &error.to_string());
                }
                self.check_image(&body["configuration"]);
                let mut made = body.clone();
                made["id"] = json!(uuid);
                made["version"] = json!(1);
                made["created_at"] = json!(now);
                made["configuration"] = sized(&body["configuration"]);
                self.applications.push(made.clone());
                created(&made)
            }
            (_, [id, ..]) if at(id).is_none() => missing(id),
            ("GET", [id]) => {
                let mut found = self.applications[at(id).unwrap()].clone();
                found["health"] = json!({"errors": [], "instances": {
                    "active": self.running, "assigned": 0, "healthy": self.running, "stopped": 2,
                    "failed": 0, "scheduling": 0, "starting": 0,
                }});
                ok(found)
            }
            ("PATCH", [id]) => {
                let held = at(id).unwrap();
                let held = &mut self.applications[held];
                if !body["max_instances"].is_null() {
                    held["max_instances"] = body["max_instances"].clone();
                }
                ok(held.clone())
            }
            ("DELETE", [id]) => {
                let held = at(id).unwrap();
                self.applications.remove(held);
                ok(json!({"message": format!("Application {id} has been deleted.")}))
            }
            ("GET", [_, "rollouts"]) if self.hides_rollouts => said(500, 1000, "simulated"),
            ("GET", [id, "rollouts"]) => {
                let theirs = self.rollouts.iter().filter(|r| r["application"] == *id);
                ok(json!(theirs.rev().collect::<Vec<_>>()))
            }
            ("POST", [id, "rollouts"]) => {
                self.check_image(&body["target_configuration"]);
                let held = at(id).unwrap();
                let held = &mut self.applications[held];
                held["active_rollout_id"] = json!(uuid);
                for before in &mut self.rollouts {
                    if before["application"] == *id && before["status"] != "reverted" {
                        before["status"] = json!("replaced");
                    }
                }
                let one = 100u64.div_ceil(held["max_instances"].as_u64().unwrap());
                let mut steps = body["steps"].as_array().unwrap().clone();
                for step in &mut steps {
                    let asked = step["step_size"]["percentage"].as_u64().unwrap();
                    step["step_size"]["percentage"] = json!(asked.max(one));
                }
                let made = json!({
                    "id": uuid, "application": id, "created_at": now, "status": "progressing",
                    "current_configuration": held["configuration"],
                    "target_configuration": sized(&body["target_configuration"]),
                    "steps": steps,
                    "progress": {"total_steps": steps.len(), "current_step": 1, "updated_instances": 0, "total_instances": self.running},
                    "health": {"errors": []}, "reads": 0,
                });
                self.rollouts.push(made.clone());
                created(&made)
            }
            ("GET", [id, "rollouts", rollout]) => {
                let held = at(id).unwrap();
                let one = self
                    .rollouts
                    .iter_mut()
                    .find(|r| r["id"] == *rollout)
                    .unwrap();
                let reads = one["reads"].as_u64().unwrap() + 1;
                one["reads"] = json!(reads);
                let over = self.reads.is_some_and(|most| reads > u64::from(most));
                if over && one["status"] == "progressing" {
                    let (status, why) = self.ends.take().unwrap_or(("completed", ""));
                    one["status"] = json!(status);
                    if status == "completed" {
                        let version = &mut self.applications[held]["version"];
                        *version = json!(version.as_u64().unwrap() + 1);
                        self.applications[held]["configuration"] =
                            one["target_configuration"].clone();
                    } else {
                        one["steps"][0]["reason"] = json!(why);
                    }
                    let fields = self.applications[held].as_object_mut().unwrap();
                    fields.remove("active_rollout_id");
                }
                ok(one.clone())
            }
            _ => panic!(
                "unexpected {method} containers/applications/{}",
                path.join("/")
            ),
        }
    }
}
