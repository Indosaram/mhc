// Real RPC mode: two commands sent to `mhc --mode rpc` carry ids req_1 and req_2, and each
// response echoes its request id. Deterministic loopback provider; isolated HOME.
// Usage: bun qa-rpc-ids.mjs <path-to-mhc>
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { startLoopback, writeOfflineAgent, markOnboardingComplete } from "./qa-loopback-lib.mjs";

const binary = process.argv[2];
if (!binary) throw new Error("usage: bun qa-rpc-ids.mjs <path-to-mhc>");
const { server, baseUrl } = startLoopback();
const home = mkdtempSync(join(tmpdir(), "maho-rpc-qa-"));
const agent = writeOfflineAgent(home, baseUrl);
markOnboardingComplete(home);

const child = Bun.spawn([binary, "--mode", "rpc", "--offline", "--no-session", "--no-tools", "--no-skills", "--no-prompt-templates", "--model", "offline/offline"], {
	cwd: home, env: { HOME: home, MAHO_CODING_AGENT_DIR: agent, PATH: process.env.PATH }, stdin: "pipe", stdout: "pipe", stderr: "pipe",
});
const stdout = new Response(child.stdout).text();
const stderr = new Response(child.stderr).text();

let exit = 0;
const deadline = setTimeout(() => child.kill("SIGKILL"), 30000);
try {
	child.stdin.write(`${JSON.stringify({ type: "get_session_stats", id: "req_1" })}\n`);
	child.stdin.write(`${JSON.stringify({ type: "get_session_stats", id: "req_2" })}\n`);
	child.stdin.end();
	const text = await stdout;
	const code = await child.exited;
	const records = text.trim().split("\n").filter(Boolean).map((line) => JSON.parse(line));
	const responses = records.filter((record) => record.type === "response");
	const byId = new Map(responses.map((record) => [record.id, record]));
	console.log(JSON.stringify({ exit: code, records: records.length, responseIds: responses.map((record) => record.id), req1: byId.get("req_1") ?? null, req2: byId.get("req_2") ?? null }));
	if (code !== 0) throw new Error(`rpc exit ${code}: ${await stderr}`);
	if (!byId.has("req_1") || !byId.has("req_2")) throw new Error(`responses did not echo req_1/req_2: ${JSON.stringify(responses.map((r) => r.id))}`);
	console.log("RPC_IDS_PASS");
} catch (error) {
	console.error(`RPC_IDS_FAIL: ${error.message}`);
	exit = 1;
} finally {
	clearTimeout(deadline);
	if (child.exitCode === null) child.kill("SIGKILL");
	server.stop(true);
	rmSync(home, { recursive: true, force: true });
	console.log(`RPC_QA_HOME_REMOVED pid=${child.pid} absent=${!await Bun.file(`/proc/${child.pid}/status`).exists()}`);
}
process.exit(exit);
