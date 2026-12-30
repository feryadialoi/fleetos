//! `fleetos models [kind]`: the models each agent CLI offers, what each tier runs and the
//! efforts it takes (specs/model-choice.md R-001), for choosing `spawn --model --effort`.

use std::process::ExitCode;

use fleetos_daemon::Client;
use fleetos_proto::AgentKind;
use serde_json::{Value, json};

/// One kind's report as lines to read.
pub fn lines(v: &Value) -> Vec<String> {
    let kind = v["kind"].as_str().unwrap_or("");
    let mut out = vec![kind.to_owned()];
    let tiers: Vec<String> = ["deep", "standard", "fast"]
        .iter()
        .map(|t| {
            let m = &v["tiers"][t];
            let model = m["model"].as_str().unwrap_or("(none)");
            match m["effort"].as_str() {
                Some(e) => format!("{t} {model} {e}"),
                None => format!("{t} {model}"),
            }
        })
        .collect();
    out.push(format!("  tiers   {}", tiers.join(" · ")));
    let efforts: Vec<&str> = v["efforts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    out.push(format!(
        "  effort  {}",
        if !efforts.is_empty() {
            efforts.join(" ")
        } else {
            let form = kind.parse::<AgentKind>().ok().and_then(|k| k.agent().variant_id.as_deref());
            form.map_or_else(|| "none".to_owned(), |f| format!("none: the variant is part of the model id ({f})"))
        }
    ));
    let models: Vec<&Value> = v["models"].as_array().into_iter().flatten().collect();
    let width = models.iter().filter_map(|m| m["id"].as_str()).map(str::len).max().unwrap_or(0);
    for m in models {
        let id = m["id"].as_str().unwrap_or("");
        let name = m["name"].as_str().unwrap_or("");
        // A model's own efforts are shown only when they differ from the kind's.
        let own: Vec<&str> = m["efforts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let note = if own != efforts && !efforts.is_empty() {
            if own.is_empty() { "  (no effort)".to_owned() } else { format!("  (effort {})", own.join(" ")) }
        } else {
            String::new()
        };
        if name == id {
            out.push(format!("  {id}{note}"));
        } else {
            out.push(format!("  {id:<width$}  {name}{note}"));
        }
    }
    out
}

pub async fn run(client: Client, kind: Option<AgentKind>, json_out: bool) -> ExitCode {
    let kinds = kind.map_or_else(AgentKind::all, |k| vec![k]);
    // Asked all at once: `agy models` alone takes seconds, as it fetches its list.
    let asks: Vec<_> = kinds
        .into_iter()
        .map(|kind| {
            let client = client.clone();
            let ask = tokio::spawn(async move { client.call("models", json!({ "kind": kind })).await });
            (kind, ask)
        })
        .collect();
    let mut failed = false;
    let mut all = Vec::new();
    let mut shown = 0;
    for (kind, ask) in asks {
        match ask.await {
            Ok(Ok(v)) if json_out => all.push(v),
            Ok(Ok(v)) => {
                if shown > 0 {
                    println!();
                }
                shown += 1;
                for l in lines(&v) {
                    println!("{l}");
                }
            }
            Ok(Err(e)) => {
                failed = true;
                eprintln!("fleetos: {kind}: {e}");
            }
            Err(e) => {
                failed = true;
                eprintln!("fleetos: {kind}: {e}");
            }
        }
    }
    if json_out {
        let v = if kind.is_some() && all.len() == 1 { all.remove(0) } else { json!(all) };
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
    }
    if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kind_reads_as_tiers_efforts_and_models() {
        let v = json!({
            "kind": "codex",
            "efforts": ["low", "medium", "high", "xhigh", "max"],
            "tiers": {
                "deep": { "model": "gpt-6-luna", "effort": "high" },
                "standard": { "model": "gpt-6-luna", "effort": "medium" },
                "fast": { "model": null, "effort": null },
            },
            "models": [
                { "id": "gpt-6-luna", "name": "GPT-6-Luna", "efforts": ["low", "medium", "high", "xhigh", "max"] },
                { "id": "gpt-5.6-luna", "name": "GPT-5.6-Luna", "efforts": ["low", "high"] },
            ],
        });
        assert_eq!(
            lines(&v),
            [
                "codex",
                "  tiers   deep gpt-6-luna high · standard gpt-6-luna medium · fast (none)",
                "  effort  low medium high xhigh max",
                "  gpt-6-luna    GPT-6-Luna",
                "  gpt-5.6-luna  GPT-5.6-Luna  (effort low high)",
            ]
        );
        let opencode = json!({ "kind": "opencode", "efforts": [], "tiers": {}, "models": [
            { "id": "anthropic/claude-fable-5", "name": "anthropic/claude-fable-5", "efforts": [] },
        ]});
        assert_eq!(
            lines(&opencode)[2..],
            [
                "  effort  none: the variant is part of the model id (provider/model#variant)",
                "  anthropic/claude-fable-5",
            ]
        );
    }
}
