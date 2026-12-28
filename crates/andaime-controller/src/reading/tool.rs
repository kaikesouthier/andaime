//! `web_fetch` of a project that reads under a limit: the page comes from here, not from its worker.

use super::Who;
use crate::run::RunCtx;
use andaime_agent::HostResult;
use andaime_core::ToolOutput;
use andaime_tools::{Fetched, OutputLimits, read_page};
use serde_json::{Value, json};
use std::time::Duration;

/// How long a call waits for a page's turn before its agent is told to go on with something else.
const WAIT: Duration = Duration::from_secs(100);

/// Runs a call of `web_fetch` by `agent`; `None` where the project reads under no limit, and the call goes to
/// the agent's worker.
pub(crate) async fn web_fetch(ctx: &RunCtx, agent: &str, args: &Value) -> Option<HostResult> {
    let project = &ctx.settings.project;
    let reader = ctx.hub.services()?.reading().of(project)?;
    let who = Who { project: project.clone(), by: agent.to_owned() };
    let get = |url: url::Url| {
        let who = &who;
        async move {
            match reader.read(&url, who, WAIT).await {
                Ok(read) => {
                    let said = read.page.said;
                    let headers = [("content-type", said.content_type), ("location", said.location)];
                    let headers = headers.into_iter().filter_map(|(name, value)| Some((name.to_owned(), value?)));
                    Ok(Fetched { status: said.status, headers: headers.collect(), body: read.page.body.to_vec() })
                }
                Err(no) => {
                    let text = format!("{url} was not read: {}.", no.told());
                    let answer = if no.only_waits() { ToolOutput::ok(text) } else { ToolOutput::error(text) };
                    Err(answer.with_metadata(json!({"url": url.as_str(), "stopped": no.code()})))
                }
            }
        }
    };
    Some(read_page(args.clone(), &OutputLimits::default(), get).await.into())
}
