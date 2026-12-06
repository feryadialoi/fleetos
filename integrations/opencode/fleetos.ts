// FleetOS live nudges for opencode 2.x (DESIGN.md section 8). Copy to
// ~/.config/opencode/plugins/fleetos.ts.
//
// When a session goes idle, `fleetos hook --kind opencode idle --json` waits for mail; when it
// arrives, the plugin admits it to that session as synthetic input, which starts a turn, so the
// agent answers an ask without the user typing. When the user sends a prompt, `busy` ends the
// watch and the mail waiting by then is added to that turn's context. The watch is armed again
// when the session is idle.
//
// The fleetos MCP server must be attached (`mcp.fleetos` in opencode.json), since a hook finds its
// session through that server. One opencode server holds one fleetos endpoint, so mail goes to
// the session that went idle last. Set FLEETOS_BIN if fleetos is not on PATH.

import { spawn } from "node:child_process";
import type { ChildProcess } from "node:child_process";

const FLEETOS = process.env.FLEETOS_BIN || "fleetos";

type Answer = { endpoint?: string; messages?: unknown[]; superseded?: boolean; text?: string };

function formatModel(m: any): string | undefined {
  if (!m) return undefined;
  if (typeof m === "string") return m || undefined;
  const id = m.id ?? m.modelID;
  if (typeof id !== "string" || !id) return undefined;
  return typeof m.providerID === "string" && m.providerID ? `${m.providerID}/${id}` : id;
}

function hook(
  event: "busy" | "idle",
  model?: string,
  onChild?: (c: ChildProcess) => void,
): Promise<Answer> {
  return new Promise((resolve) => {
    const args = ["hook", "--kind", "opencode", event, "--json"];
    if (model) args.push("--model", model);
    let child: ChildProcess;
    try {
      child = spawn(FLEETOS, args, {
        stdio: ["ignore", "pipe", "ignore"],
      });
    } catch {
      return resolve({});
    }
    onChild?.(child);
    let out = "";
    child.stdout?.on("data", (d) => (out += d));
    child.on("error", () => resolve({}));
    child.on("close", () => {
      try {
        resolve(JSON.parse(out));
      } catch {
        resolve({}); // no daemon, no session, or the watch was killed
      }
    });
  });
}

export default {
  id: "fleetos-nudge",
  async setup(ctx: any) {
    let watch: ChildProcess | undefined;
    let watching: string | undefined;
    const mail = new Map<string, string>();

    async function sessionModel(sessionID: string): Promise<string | undefined> {
      try {
        const info = await ctx.session.get?.({ sessionID });
        return formatModel(info?.model ?? info?.data?.model);
      } catch {
        return undefined;
      }
    }

    // Watch for mail for this session; at most one watch, for the session idle last.
    async function arm(sessionID: string) {
      watching = sessionID;
      if (watch) return;
      const model = await sessionModel(sessionID);
      const answer = await hook("idle", model, (c) => (watch = c));
      watch = undefined;
      const target = watching;
      if (!target) return;
      if (answer.text) {
        watching = undefined;
        try {
          await ctx.session.synthetic({ sessionID: target, text: answer.text, metadata: { source: "fleetos" } });
        } catch {
          // the session is gone; the next idle session arms again
        }
      } else if (!answer.superseded && answer.endpoint) {
        arm(target); // the watch timed out with no mail: keep watching
      }
    }

    await ctx.session.hook("prompt", async (event: any) => {
      watching = undefined;
      const model = await sessionModel(event.sessionID);
      const answer = await hook("busy", model);
      if (answer.text) mail.set(event.sessionID, answer.text);
      else mail.delete(event.sessionID);
    });
    await ctx.session.hook("context", (event: any) => {
      const text = mail.get(event.sessionID);
      if (text) event.system.push({ type: "text", text });
    });
    await ctx.session.hook("experimental.idle", async (event: any) => {
      mail.delete(event.sessionID);
      // Do not hold the session's idle step on a watch that may run for hours.
      arm(event.sessionID);
    });
    return () => {
      watching = undefined;
      watch?.kill();
    };
  },
};
