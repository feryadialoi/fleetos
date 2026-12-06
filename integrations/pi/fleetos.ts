// FleetOS live nudges for pi (DESIGN.md section 8). Copy to ~/.pi/agent/extensions/fleetos.ts.
//
// While the session is idle, `fleetos hook --kind pi idle --json` waits for mail; when it
// arrives, the extension sends it as a message that starts a turn, so the agent answers an ask
// without the user typing. When the user starts a turn, `busy` ends the watch and the mail
// waiting by then is added to that turn. The watch is armed again once pi settles.
//
// Needs the fleetos MCP server attached to the session (`pi mcp add fleetos -- fleetos mcp --kind pi`),
// since a hook finds its session through that server. Set FLEETOS_BIN if fleetos is not on PATH.

import { spawn, type ChildProcess } from "node:child_process";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

const FLEETOS = process.env.FLEETOS_BIN || "fleetos";

type Answer = { endpoint?: string; messages?: unknown[]; superseded?: boolean; text?: string };
type ModelRef = { id?: string; provider?: string } | undefined;

function modelId(m: ModelRef): string | undefined {
  if (!m?.id) return undefined;
  return m.provider ? `${m.provider}/${m.id}` : m.id;
}

function hook(
  event: "busy" | "idle",
  model?: string,
  onChild?: (c: ChildProcess) => void,
): Promise<Answer> {
  return new Promise((resolve) => {
    const args = ["hook", "--kind", "pi", event, "--json"];
    if (model) args.push("--model", model);
    const child = spawn(FLEETOS, args, {
      stdio: ["ignore", "pipe", "ignore"],
    });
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

export default function (pi: ExtensionAPI) {
  let watch: ChildProcess | undefined;
  let open = false;
  let currentModel: string | undefined;

  function remember(m: ModelRef) {
    const id = modelId(m);
    if (id) currentModel = id;
  }

  function deliver(text: string) {
    pi.sendMessage({ customType: "fleetos", content: text, display: true }, { triggerTurn: true });
  }

  async function arm() {
    if (!open || watch) return;
    const answer = await hook("idle", currentModel, (c) => (watch = c));
    watch = undefined;
    if (answer.text) {
      deliver(answer.text);
    } else if (open && !answer.superseded && answer.endpoint) {
      arm(); // the watch timed out with no mail: keep watching
    }
  }

  pi.on("session_start", async (_event, ctx) => {
    remember(ctx.model);
    open = true;
    arm();
  });

  pi.on("model_select", async (event, ctx) => {
    remember(event.model ?? ctx.model);
  });

  pi.on("before_agent_start", async (event, ctx) => {
    remember(ctx.model);
    // A run the watch started already carries its mail.
    if (event.messageType !== "user") return;
    const answer = await hook("busy", currentModel);
    if (answer.text) {
      return { message: { customType: "fleetos", content: answer.text, display: true } };
    }
  });

  pi.on("agent_settled", async (_event, ctx) => {
    remember(ctx.model);
    arm();
  });

  pi.on("session_shutdown", async () => {
    open = false;
    watch?.kill();
    watch = undefined;
  });
}
