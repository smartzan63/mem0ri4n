// mem0ri4n plugin for OpenCode. Plain ESM, no dependencies.
//
// - MCP: registers `mem0ri4n` (personal) and `mem0ri4n-team` as local stdio
//   servers run by `mem0ri4n-connect bridge`. A side the mode leaves out shows
//   no tools; the team side refuses writes.
// - Recall: runs `mem0ri4n-connect run prompt` (the same hook binary as the
//   Claude Code and Codex plugins) on each user message and adds its context
//   as a synthetic part (v1) or to the system prompt (v2). The first message
//   of a session also gets the session-start context (the repo's top-level
//   index): in v1 on that message, in v2 in the system prompt of every turn.
// - Pointers: runs `mem0ri4n-connect run tools` on each user message and
//   after each shell or read tool call, with the payload shape the Claude
//   Code hooks send. The pointers go into the tool's result (v1: success
//   only; v2: success, and a failed call's pointers go into the next model
//   request's system prompt) or, for a message, next to the recall context.
// - Keys: the connect page (`mem0ri4n-connect connect --harness opencode`)
//   saves them to ~/.config/mem0ri4n/opencode.env, mode 600. Nothing here
//   reads or holds a key.
//
// One default export for both hosts, as the rembr OpenCode plugin (MIT) does:
// OpenCode v2 calls `setup()`, v1 calls `server()`.
import { spawn } from "node:child_process"

const HARNESS = ["--harness", "opencode"]
const CONNECT = process.env.MEM0RI4N_CONNECT_BIN || "mem0ri4n-connect"
const TIMEOUT_MS = 10_000

function mcpEntries() {
  const environment = {}
  for (const name of ["XDG_CONFIG_HOME", "MEM0RI4N_CONFIG_FILE", "MEM0RI4N_TEAM_RECALL", "HOME", "PATH"]) {
    if (process.env[name]) environment[name] = process.env[name]
  }
  const entry = (side) => ({
    type: "local",
    command: [CONNECT, "bridge", side, ...HARNESS],
    environment,
    enabled: true,
  })
  return { "mem0ri4n": entry("personal"), "mem0ri4n-team": entry("team") }
}

// Runs one hook and returns its stdout; "" on any failure, like every hook.
function runHook(sub, input) {
  return new Promise((resolve) => {
    let out = ""
    let child
    try {
      child = spawn(CONNECT, ["run", sub, ...HARNESS], { stdio: ["pipe", "pipe", "ignore"] })
    } catch {
      resolve("")
      return
    }
    const timer = setTimeout(() => child.kill("SIGKILL"), TIMEOUT_MS)
    child.on("error", () => { clearTimeout(timer); resolve("") })
    child.stdout.on("data", (d) => { out += d })
    child.on("close", () => { clearTimeout(timer); resolve(out) })
    child.stdin.on("error", () => {})
    child.stdin.end(JSON.stringify(input))
  })
}

// The session-start hook's context (the repo's top-level index, a lagging
// index line), "" when there is none.
async function hookContext(sub, input) {
  const out = await runHook(sub, input)
  try {
    return JSON.parse(out)?.hookSpecificOutput?.additionalContext || ""
  } catch {
    return ""
  }
}

export async function startContext(sessionID, cwd) {
  if (!sessionID) return ""
  return hookContext("session-start", {
    session_id: sessionID,
    cwd,
    hook_event_name: "SessionStart",
    source: "startup",
  })
}

// The prompt recall and the prompt's repo pointers, joined.
export async function recallContext(sessionID, prompt, cwd) {
  if (!sessionID || !prompt || !prompt.trim()) return ""
  const input = { session_id: sessionID, prompt, cwd, hook_event_name: "UserPromptSubmit" }
  const parts = await Promise.all([hookContext("prompt", input), hookContext("tools", input)])
  return parts.filter(Boolean).join("\n\n")
}

// An OpenCode tool call as the Claude Code hook payload `tools` reads, or
// null for a tool it does not use. Shell is `bash` in v1 and `shell` in v2;
// read takes `filePath` in v1 and `path` in v2.
export function toolPayload(sessionID, cwd, tool, args, failed = false, error = "") {
  if (!sessionID) return null
  const name = String(tool || "").toLowerCase()
  if (name === "bash" || name === "shell") {
    const command = args?.command
    if (typeof command !== "string" || !command.trim()) return null
    const base = { session_id: sessionID, cwd, tool_name: "Bash", tool_input: { command } }
    return failed
      ? { ...base, hook_event_name: "PostToolUseFailure", error: String(error || "") }
      : { ...base, hook_event_name: "PostToolUse" }
  }
  if (name === "read" && !failed) {
    const file = args?.filePath ?? args?.path
    if (typeof file !== "string" || !file) return null
    return { session_id: sessionID, cwd, hook_event_name: "PostToolUse", tool_name: "Read", tool_input: { file_path: file } }
  }
  return null
}

export async function toolsContext(payload) {
  return payload ? hookContext("tools", payload) : ""
}

// v2 `execute.after`: the model sees `result.content` (text or text parts),
// or the JSON of `result.output` when there is no content.
function withText(result, text) {
  const c = result?.content
  let parts
  if (typeof c === "string" && c) parts = [{ type: "text", text: c }]
  else if (Array.isArray(c) && c.length) parts = c
  else {
    const o = result?.output
    parts = [{ type: "text", text: typeof o === "string" ? o : JSON.stringify(o ?? "") }]
  }
  return { ...result, content: [...parts, { type: "text", text }] }
}

function addServers(mcp) {
  for (const [name, entry] of Object.entries(mcpEntries())) {
    // Never overwrite an entry the user configured by hand.
    if (!mcp.get(name)) mcp.set(name, entry)
  }
}

async function server({ directory } = {}) {
  const started = new Set()
  return {
    config: async (cfg) => {
      cfg.mcp ??= {}
      addServers({ get: (n) => cfg.mcp[n], set: (n, v) => { cfg.mcp[n] = v } })
    },
    "chat.message": async (input, output) => {
      const sessionID = input?.sessionID ?? output?.message?.sessionID
      if (!sessionID) return
      let start = ""
      if (!started.has(sessionID)) {
        started.add(sessionID)
        start = await startContext(sessionID, directory)
      }
      const prompt = (output?.parts ?? [])
        .filter((p) => p.type === "text" && typeof p.text === "string" && !p.synthetic)
        .map((p) => p.text)
        .join("\n")
      const recalled = await recallContext(sessionID, prompt, directory)
      const context = [start, recalled].filter(Boolean).join("\n\n")
      if (!context) return
      output.parts.push({
        id: `prt_mem0ri4n_${output.message.id}`,
        sessionID,
        messageID: output.message.id,
        type: "text",
        synthetic: true,
        text: context,
      })
    },
    "tool.execute.after": async (input, output) => {
      if (typeof output?.output !== "string") return
      const context = await toolsContext(toolPayload(input?.sessionID, directory, input?.tool, input?.args))
      if (context) output.output += `\n\n${context}`
    },
  }
}

export default {
  id: "mem0ri4n",
  server,
  async setup(ctx) {
    await ctx.mcp.transform((editor) => addServers(editor))
    const cwd = ctx.location?.directory
    const recalled = new Map()
    const started = new Map()
    const pending = new Map()
    await ctx.session.hook("prompt", async (event) => {
      if (event.sessionID && !started.has(event.sessionID)) {
        started.set(event.sessionID, await startContext(event.sessionID, cwd))
      }
      const context = await recallContext(event.sessionID, event.prompt?.text, cwd)
      if (context) recalled.set(event.sessionID, context)
      else recalled.delete(event.sessionID)
    })
    await ctx.session.hook("context", (event) => {
      const start = started.get(event.sessionID)
      if (start) event.system.push({ type: "text", text: start })
      const context = recalled.get(event.sessionID)
      if (context) event.system.push({ type: "text", text: context })
      const late = pending.get(event.sessionID)
      if (late) {
        pending.delete(event.sessionID)
        event.system.push({ type: "text", text: late })
      }
    })
    if (typeof ctx.tool?.hook !== "function") return
    await ctx.tool.hook("execute.after", async (event) => {
      const exit = event.result?.output?.exitCode
      const failed = event.status === "error" || (typeof exit === "number" && exit !== 0)
      const error = event.status === "error"
        ? String(event.error?.message ?? "")
        : failed ? String(event.result?.output?.output ?? "").slice(-2000) : ""
      const context = await toolsContext(toolPayload(event.sessionID, cwd, event.tool, event.input, failed, error))
      if (!context) return
      if (event.status === "completed" && event.result) event.result = withText(event.result, context)
      else pending.set(event.sessionID, context)
    })
  },
}
