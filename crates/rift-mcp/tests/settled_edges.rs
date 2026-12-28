//! `edges` answers after the global index has answered for the library names in them.

use serde_json::Value;

use crate::workspace_client::{TestResult, call_retrying_acceptance, tool_request};

/// The answer of one `edges` request once the global index has answered for its library
/// targets: an earlier answer names those it had to go without in one warning.
pub(crate) async fn settled_edges(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    arguments: &Value,
) -> TestResult<Value> {
    const ATTEMPTS: usize = 200;
    const DELAY: std::time::Duration = std::time::Duration::from_millis(50);
    for _attempt in 0..ATTEMPTS {
        let answer = call_retrying_acceptance(client, tool_request("edges", arguments)).await?;
        if !awaits_global_answer(&answer) {
            return Ok(answer);
        }
        tokio::time::sleep(DELAY).await;
    }
    Err(format!("the global index did not answer for {arguments}").into())
}

/// Whether an `edges` answer goes without library targets the global index had not answered.
pub(crate) fn awaits_global_answer(answer: &Value) -> bool {
    answer["warnings"].as_array().is_some_and(|warnings| {
        warnings
            .iter()
            .any(|warning| warning["code"] == "global_answer_pending")
    })
}
