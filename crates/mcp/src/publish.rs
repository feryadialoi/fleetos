//! `fleetos_publish`: give a page to FleetOS (specs/pages.md). The file is read here, where the
//! agent is, and sent to fleetosd in parts when it is large.

use fleetos_daemon::client::ClientError;
use fleetos_daemon::pages::{MAX_PAGE, calls, name_from, too_big};
use serde_json::{Value, json};

use super::State;

/// The text of a file of at most 5 MiB, read off the runtime's threads.
async fn read(path: std::path::PathBuf, shown: &str) -> Result<String, String> {
    let shown = shown.to_owned();
    tokio::task::spawn_blocking(move || {
        let size = std::fs::metadata(&path).map_err(|e| format!("{shown}: {e}"))?.len();
        let size = usize::try_from(size).unwrap_or(usize::MAX);
        if size > MAX_PAGE {
            return Err(format!("bad_page: {}", too_big(size)));
        }
        std::fs::read_to_string(&path).map_err(|e| format!("bad_page: {shown} is not a text file: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(crate) async fn publish(state: &State, args: Value) -> Result<Value, String> {
    let text = |key: &str| args.get(key).and_then(Value::as_str).filter(|t| !t.is_empty());
    let (html, file) = match (text("file"), text("html")) {
        (Some(file), _) => {
            let path = state.cfg.cwd.as_deref().map(std::path::PathBuf::from).unwrap_or_default().join(file);
            let html = read(path, file).await?;
            (html, Some(file))
        }
        (None, Some(html)) => (html.to_owned(), None),
        (None, None) => return Err("give the `file` to publish, or its `html`".into()),
    };
    let name = match (text("name"), file, text("title")) {
        (Some(name), _, _) => name.to_owned(),
        (None, Some(file), _) => name_from(file.rsplit('/').next().unwrap_or(file)),
        (None, None, Some(title)) => name_from(title),
        (None, None, None) => "page".to_owned(),
    };
    let id = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    let mut answer = Value::Null;
    for call in calls(&name, text("title"), &html, &id).map_err(|e| format!("bad_page: {e}"))? {
        answer = state.call_as("publish", call).await.map_err(|e| match &e {
            ClientError::Rpc(rpc) => match rpc.reason() {
                Some(code) => format!("{code}: {}", rpc.message),
                None => rpc.message.clone(),
            },
            _ => e.to_string(),
        })?;
    }
    Ok(json!({ "id": answer["id"], "version": answer["version"], "url": answer["url"] }))
}
