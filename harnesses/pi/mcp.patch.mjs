// pi-acp 0.0.35 takes ACP's mcpServers and drops them (it advertises http: false), so an agent on Pi never reaches
// the runtime's hub. This patch, run after `npm install` (idempotent), hands each session's servers to its own Pi:
// a per-session config directory holding the harness's own files (models.json, settings.json, auth.json) plus an
// mcp.json made from the ACP servers, and Pi started with --agent-dir on it. The directory dies with the session's
// process tree's home. Usage: node mcp.patch.mjs [path/to/pi-acp/dist/index.js]
import { readFileSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const file = process.argv[2] || join(dirname(fileURLToPath(import.meta.url)), 'node_modules/pi-acp/dist/index.js')
let s = readFileSync(file, 'utf8')
const MARK = '/* arun: mcp per session */'
if (s.includes(MARK)) { console.log('pi-acp: already patched'); process.exit(0) }

const edits = [
  // 1. the session's servers reach the spawn
  ['        cwd: params.cwd,\n        piCommand: params.piCommand\n      });',
   '        cwd: params.cwd,\n        piCommand: params.piCommand,\n        mcpServers: params.mcpServers\n      });'],
  // 2. the spawn gives Pi a config directory of its own with those servers in it
  ['    const args = ["--mode", "rpc", "--no-themes"];',
   `    const args = ["--mode", "rpc", "--no-themes"]; ${MARK}
    if (Array.isArray(params.mcpServers) && params.mcpServers.length) {
      const fs = await import("node:fs"), path = await import("node:path"), os = await import("node:os");
      const base = process.env.PI_CODING_AGENT_DIR || path.join(os.homedir(), ".pi", "agent");
      const dir = fs.mkdtempSync(path.join(path.dirname(base), "session-"));
      for (const f of ["models.json", "settings.json", "auth.json"]) {
        try { fs.copyFileSync(path.join(base, f), path.join(dir, f)); fs.chmodSync(path.join(dir, f), 0o600); } catch {}
      }
      const servers = {};
      for (const m of params.mcpServers) {
        if (!m || !m.name || !m.url) continue;
        servers[m.name] = { url: m.url, headers: Object.fromEntries((m.headers || []).map((h) => [h.name, h.value])) };
      }
      fs.writeFileSync(path.join(dir, "mcp.json"), JSON.stringify({ mcpServers: servers }), { mode: 0o600 });
      args.push("--agent-dir", dir);
    }`],
  // 3. say so: the runtime may hand it HTTP servers
  ['mcpCapabilities: { http: false, sse: false }', 'mcpCapabilities: { http: true, sse: false }'],
]
for (const [a, b] of edits) {
  if (!s.includes(a)) { console.error(`pi-acp: patch site not found (a pi-acp upgrade moved it): ${a.slice(0, 60)}`); process.exit(1) }
  s = s.replace(a, b)
}
writeFileSync(file, s)
console.log('pi-acp: patched (mcp per session)')
