//! `fleetos publish <file>`: give an HTML file to FleetOS as a page (specs/pages.md). It does
//! what the tool `fleetos_publish` does, so an agent without MCP can publish too.

use std::path::Path;
use std::process::ExitCode;

use fleetos_daemon::Client;
use fleetos_daemon::client::ClientError;
use fleetos_daemon::pages::{MAX_PAGE, calls, name_from, too_big};
use serde_json::{Value, json};

/// Publish `file`, as `caller`: an agent is named by the process it runs in, so the claim of
/// `human` in an agent's shell is that agent.
pub async fn run(client: Client, caller: String, file: &Path, title: Option<String>, name: Option<String>) -> ExitCode {
    match publish(&client, &caller, file, title, name).await {
        Ok(v) => {
            println!("Published {}, version {}", v["title"].as_str().unwrap_or("the page"), v["version"]);
            println!("{}", v["url"].as_str().unwrap_or(""));
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("fleetos: {why}");
            ExitCode::FAILURE
        }
    }
}

async fn publish(client: &Client, caller: &str, file: &Path, title: Option<String>, name: Option<String>) -> Result<Value, String> {
    let shown = file.display();
    let size = std::fs::metadata(file).map_err(|e| format!("{shown}: {e}"))?.len();
    let size = usize::try_from(size).unwrap_or(usize::MAX);
    if size > MAX_PAGE {
        return Err(too_big(size));
    }
    let html = std::fs::read_to_string(file).map_err(|e| format!("{shown} is not a text file: {e}"))?;
    let name = name.unwrap_or_else(|| name_from(&file.file_name().map_or_else(String::new, |f| f.to_string_lossy().into_owned())));
    let id = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    let mut answer = Value::Null;
    for mut call in calls(&name, title.as_deref(), &html, &id)? {
        call["as"] = json!(caller);
        answer = client.call("publish", call).await.map_err(|e| match &e {
            ClientError::Rpc(rpc) => rpc.message.clone(),
            _ => e.to_string(),
        })?;
    }
    Ok(answer)
}
