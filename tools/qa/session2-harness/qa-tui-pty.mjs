// Drives the real mhc interactive TUI in a PTY (Bun.Terminal), renders the byte stream with
// @xterm/headless at 120x36, and captures startup + a loopback reply. Advances only on observed
// screen state, never on fixed sleeps. Deterministic loopback provider; isolated HOME.
// Usage: bun qa-tui-pty.mjs <path-to-mhc> <out-dir>
import { mkdirSync, mkdtempSync, realpathSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { REPLY, startLoopback, writeOfflineAgent, markOnboardingComplete } from "./qa-loopback-lib.mjs";

const binary = process.argv[2];
const outDir = process.argv[3];
if (!binary || !outDir) throw new Error("usage: bun qa-tui-pty.mjs <path-to-mhc> <out-dir>");
const XTERM = "/home/indo/.bun/install/cache/@xterm/headless@6.0.0@@@1/lib-headless/xterm-headless.js";
const { Terminal } = await import(XTERM);

const COLS = Number(process.env.QA_TUI_COLS ?? 120), ROWS = Number(process.env.QA_TUI_ROWS ?? 36);
// Versioned-copy extension (harness-v2): pass the pinned --tui-mode when QA_TUI_MODE=fullscreen.
const MODE = process.env.QA_TUI_MODE ?? "regular";
mkdirSync(outDir, { recursive: true });
const { server, baseUrl } = startLoopback();
// Owned temp roots honor the configured TMPDIR (node:os.tmpdir()), never a hardcoded /tmp, so a
// QA run never writes to the small /tmp tmpfs user quota (EDQUOT os error 122).
const home = mkdtempSync(join(tmpdir(), "maho-tui-home-"));
const agent = writeOfflineAgent(home, baseUrl);
const cwd = realpathSync(mkdtempSync(join(tmpdir(), "maho-tui-cwd-")));
markOnboardingComplete(cwd);

const vt = new Terminal({ cols: COLS, rows: ROWS, allowProposedApi: true, scrollback: 0 });
let raw = "";
const decoder = new TextDecoder("utf-8");
const waiters = new Set();
const screen = () => {
	const buf = vt.buffer.active;
	const out = [];
	for (let y = 0; y < ROWS; y++) out.push(buf.getLine(buf.viewportY + y)?.translateToString(true) ?? "");
	return out.join("\n");
};
const check = () => { const text = screen(); for (const w of waiters) if (w.pred(text)) (waiters.delete(w), w.resolve(text)); };
const waitFor = (label, pred, ms = 45000) => new Promise((resolvePromise, reject) => {
	const w = { pred, resolve: resolvePromise };
	const timer = setTimeout(() => (waiters.delete(w), reject(new Error(`timeout waiting for ${label}`))), ms);
	w.resolve = (t) => (clearTimeout(timer), resolvePromise(t));
	waiters.add(w);
	check();
});

const modeArgs = ["--tui-mode", MODE === "fullscreen" ? "fullscreen" : "regular"];
const proc = Bun.spawn([binary, ...modeArgs, "--offline", "--no-tools", "--no-skills", "--no-prompt-templates", "--model", "offline/offline"], {
	cwd,
	env: { PATH: process.env.PATH, TMPDIR: tmpdir(), HOME: home, MAHO_CODING_AGENT_DIR: agent, TERM: "xterm-256color", COLORTERM: "truecolor", LANG: "en_US.UTF-8" },
	terminal: { cols: COLS, rows: ROWS, data(_t, data) { const s = typeof data === "string" ? data : decoder.decode(data, { stream: true }); raw += s; vt.write(s, check); } },
});
const exited = proc.exited;
// The editor prompt (❯) plus the model name in the footer mark a fully rendered, READY-AND-IDLE
// TUI. Onboarding is pre-completed, so there is no startup turn; require the working indicator to
// be absent so "ready" means an idle prompt (observed state, never a fixed sleep).
const ready = (t) => t.includes("\u276f") && t.includes("offline") && !t.includes("Working (");
const save = (name, text) => writeFileSync(join(outDir, `${name}.txt`), `${text.split("\n").map((l) => l.trimEnd()).join("\n")}\n`);

const log = [];
let exit = 0, code;
try {
	const startup = await waitFor("rendered TUI (editor prompt + model footer)", ready);
	save("startup", startup);
	log.push(`startup: editor prompt and offline model footer on screen`);
	proc.terminal.write("hello");
	await waitFor("typed hello in editor", (t) => /hello/.test(t));
	proc.terminal.write("\r");
	const reply = await waitFor("loopback reply rendered and idle", (t) => t.includes(REPLY) && !t.includes("Working ("));
	save("reply", reply);
	log.push(`reply: ${JSON.stringify(REPLY)} rendered on screen after typing hello`);
	proc.terminal.write("\x03");
	proc.terminal.write("\x03");
	code = await Promise.race([exited, new Promise((_, rej) => setTimeout(() => rej(new Error("timeout waiting for exit after Ctrl+C x2")), 20000))]);
	log.push(`quit: Ctrl+C x2 -> process exit code ${code}`);
} catch (error) {
	log.push(`FAIL: ${error.message}`);
	save("failure-screen", screen());
	proc.kill("SIGKILL");
	code = await exited;
	log.push(`killed after failure, exit ${code}`);
	exit = 1;
}
raw += decoder.decode();
writeFileSync(join(outDir, "terminal-ansi.txt"), raw);
writeFileSync(join(outDir, "drive.log"), `${log.join("\n")}\n`);
writeFileSync(join(outDir, "metadata.json"), JSON.stringify({ binary, binarySha256: createHash("sha256").update(readFileSync(binary)).digest("hex"), cols: COLS, rows: ROWS, mode: MODE, exitCode: code, loopback: true, ansiSha256: createHash("sha256").update(raw).digest("hex") }, null, 2) + "\n");
console.log(log.join("\n"));
vt.dispose();
server.stop(true);
rmSync(home, { recursive: true, force: true });
rmSync(cwd, { recursive: true, force: true });
console.log(`TUI_QA_HOME_REMOVED`);
process.exit(exit);
