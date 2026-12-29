use std::collections::BTreeMap;

use futures_util::future::join_all;
use plakd_wire_types::workspace_view::{SessionRoute, WorkspaceReadError as Failure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::RowFields;
use super::super::socket::ProcessStop;
use super::{HomeActor, HomePlatform, HomeResponse, IngressIdentity, Result};
use crate::hosted::cloud::runner::workspace_view::{self, Placement, SessionRead};

const WIDTH: usize = 6;

/// One Tree node selected by a process read or stop.
#[derive(Deserialize)]
pub struct ProcessTarget {
    /// Runner line when assigned.
    pub line_id: Option<String>,
    /// Tree node id.
    pub agent_id: String,
    /// Absent at the root.
    pub parent_agent_id: Option<String>,
    /// Stable machine id.
    pub runner_id: Option<String>,
}

/// One machine and all selected lines placed there.
#[derive(Debug, Serialize)]
pub struct ProcessGroup {
    /// Configured runner alias.
    pub name: String,
    /// Expected paired machine.
    pub runner_id: String,
    /// Line id to agent label.
    pub lines: BTreeMap<String, String>,
}

/// Group by the saved machine, never a mutable runner alias. A missing pin
/// fails the whole read rather than silently omitting part of the tree.
pub fn process_groups(
    targets: &[ProcessTarget],
    root: &str,
    machine: &str,
    pins: &BTreeMap<String, String>,
) -> Option<Vec<ProcessGroup>> {
    let group = |name: &str, id: &str| ProcessGroup {
        name: name.into(),
        runner_id: id.into(),
        lines: BTreeMap::new(),
    };
    let mut groups: Vec<ProcessGroup> = Vec::new();
    for target in targets {
        let Some(line) = &target.line_id else {
            continue;
        };
        let id = target.runner_id.as_deref().filter(|id| !id.is_empty())?;
        let index = if let Some(index) = groups.iter().position(|g| g.runner_id == id) {
            index
        } else {
            let name = if id == machine { root } else { pins.get(id)? };
            groups.push(group(name, id));
            groups.len() - 1
        };
        let agent = if target.parent_agent_id.is_none() {
            "root"
        } else {
            &target.agent_id
        };
        groups[index].lines.insert(line.clone(), agent.into());
    }
    if groups.is_empty() {
        groups.push(group(root, machine));
    }
    Some(groups)
}

/// Result of stopping one or more Lines.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopAnswer {
    /// All stops were accepted, including an empty selection.
    Accepted,
    /// Every Line definitely refused.
    Refused,
    /// Mixed answers or at least one ambiguous RPC.
    Unknown,
    /// No Line implements this operation.
    NotServed,
}

/// No short circuit: a refusal or lost reply cannot undo earlier stops or
/// prevent later lines from being asked.
pub async fn stop_each_line<'a, F: Future<Output = StopAnswer>>(
    lines: &'a [String],
    stop: impl Fn(&'a str) -> F,
) -> StopAnswer {
    let mut result = None;
    for batch in lines.chunks(WIDTH) {
        for answer in join_all(batch.iter().map(|line| stop(line))).await {
            result = Some(if result.is_none_or(|prior| prior == answer) {
                answer
            } else {
                StopAnswer::Unknown
            });
        }
    }
    result.unwrap_or(StopAnswer::Accepted)
}

fn process_line(id: &str) -> Option<&str> {
    let (line, number) = id.rsplit_once(":p")?;
    (!line.is_empty()
        && (1..=10).contains(&number.len())
        && !number.starts_with('0')
        && number.bytes().all(|b| b.is_ascii_digit()))
    .then_some(line)
}

type ReadResult<T> = std::result::Result<T, Failure>;

pub(super) async fn collect_processes<'a, F: Future<Output = ReadResult<Value>>>(
    groups: &'a [ProcessGroup],
    read: impl Fn(&'a ProcessGroup) -> F,
) -> ReadResult<Value> {
    let mut processes = Vec::new();
    let mut bytes = r#"{"processes":[]}"#.len();
    for batch in groups.chunks(WIDTH) {
        for answer in join_all(batch.iter().map(&read)).await {
            let Value::Array(rows) = answer?["processes"].take() else {
                return Err(Failure::RunnerUnavailable);
            };
            for row in rows {
                bytes += row.to_string().len() + usize::from(!processes.is_empty());
                if bytes > 256 * 1024 {
                    return Err(Failure::TooLarge);
                }
                processes.push(row);
            }
        }
    }
    Ok(json!({"processes":processes}))
}

impl<P: HomePlatform> HomeActor<P> {
    async fn targets(&self, tree: &str, node: Option<&str>) -> ReadResult<Vec<ProcessTarget>> {
        let targets = self
            .host()
            .tree_process_targets(tree, node)
            .await
            .map_err(|_| Failure::Io)?;
        match targets.len() {
            0 => Err(Failure::UnknownNode),
            1..=257 => Ok(targets),
            _ => Err(Failure::Io),
        }
    }

    pub(super) async fn stop_lines(
        &self,
        identity: &IngressIdentity,
        stop: &ProcessStop,
    ) -> Result<String> {
        if !self.allowed(identity)? {
            return Ok("refused".into());
        }
        let tree = &stop.tree_id;
        if self
            .run(|tx| tx.directory_rows(Some(tree), RowFields::default()))?
            .is_empty()
        {
            return Ok("unknown_node".into());
        }
        let targets = match self.targets(tree, stop.agent.as_deref()).await {
            Ok(targets) => targets,
            Err(Failure::UnknownNode) => return Ok("unknown_node".into()),
            Err(_) => return Ok("unknown".into()),
        };
        let mut lines: Vec<_> = targets.into_iter().filter_map(|t| t.line_id).collect();
        if let Some(id) = &stop.id {
            lines.retain(|s| Some(s.as_str()) == process_line(id));
            if lines.is_empty() {
                return Ok("unknown_node".into());
            }
        }
        let answer = stop_each_line(&lines, |line| {
            self.host()
                .line_stop_processes(line, stop.id.as_deref(), stop.interrupt)
        })
        .await;
        Ok(serde_json::to_value(answer)?
            .as_str()
            .unwrap_or("unknown")
            .to_owned())
    }

    /// The command of a process the root of `tree` has running, when its
    /// runner can be asked.
    pub(super) async fn root_process(&self, tree: &str) -> Option<String> {
        let rows = self
            .run(|tx| tx.directory_rows(Some(tree), RowFields::default()))
            .ok()?;
        let session = rows.first()?.body.as_ref()?["session"].as_str()?.to_owned();
        let body = json!({"node": tree}).to_string();
        let read = self
            .workspace_read(&session, "processes", Some(&body))
            .await;
        let read = read.ok()?;
        let running = read["processes"]
            .as_array()?
            .iter()
            .find(|process| matches!(process["status"].as_str(), Some("running" | "stopping")))?;
        Some(running["command"].as_str().unwrap_or_default().to_owned())
    }

    pub(super) async fn session_read(
        &self,
        session: &str,
        route: &str,
        body: Option<&str>,
    ) -> HomeResponse {
        match self.workspace_read(session, route, body).await {
            Ok(value) => HomeResponse::json(200, value),
            Err(error) => HomeResponse::json(error.status(), json!({"error":error})),
        }
    }

    async fn workspace_read(
        &self,
        session: &str,
        route: &str,
        body: Option<&str>,
    ) -> ReadResult<Value> {
        let text = body.ok_or(Failure::InvalidRequest)?;
        let (_, tree, row) = self
            .run(|tx| tx.find_session(session))
            .map_err(|_| Failure::Io)?
            .ok_or(Failure::UnknownSession)?;
        let field = |key: &str| row["runner"][key].as_str().ok_or(Failure::NoWorkspace);
        let (name, machine, root, cwd) = (
            field("name")?,
            field("runner_id")?,
            field("workspace_root")?,
            field("workspace_cwd")?,
        );
        let route = SessionRoute::parse(route).ok_or(Failure::InvalidRequest)?;
        let placement = |lines| Placement {
            root: root.into(),
            cwd: cwd.into(),
            lines,
        };
        if !matches!(route, SessionRoute::Processes) {
            // A re-paired alias cannot interpret even the request against the
            // new machine. Reject it before decoding the workspace verb.
            let runner = self
                .route(name, machine)
                .ok_or(Failure::RunnerUnavailable)?;
            let request = SessionRead::parse(route, text)?;
            if let Some(node) = request.node() {
                self.targets(&tree, Some(node)).await?;
            }
            return workspace_view::read(
                runner.host.as_ref(),
                self.expected(&runner),
                &placement(BTreeMap::new()),
                &request,
            )
            .await;
        }
        let request = SessionRead::parse(route, text)?;
        let targets = self.targets(&tree, request.node()).await?;
        let pins = self
            .run(|tx| tx.runner_pins())
            .map_err(|_| Failure::Io)?
            .into_iter()
            .map(|(alias, pin)| (pin.machine, alias))
            .collect();
        let groups =
            process_groups(&targets, name, machine, &pins).ok_or(Failure::RunnerUnavailable)?;
        collect_processes(&groups, |group| async {
            let runner = self
                .route(&group.name, &group.runner_id)
                .ok_or(Failure::RunnerUnavailable)?;
            workspace_view::read(
                runner.host.as_ref(),
                self.expected(&runner),
                &placement(group.lines.clone()),
                &request,
            )
            .await
        })
        .await
    }
}
