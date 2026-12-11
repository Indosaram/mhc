// Deterministic loopback print: `mhc -p` against a fixed openai-completions endpoint prints the
// same bytes on two runs and exits 0. No external network; the loopback returns one fixed reply.
// Usage: bun qa-loopback-print.mjs <path-to-mhc>
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { REPLY, startLoopback, writeOfflineAgent, markOnboardingComplete } from "./qa-loopback-lib.mjs";

const binary = process.argv[2];
if (!binary) throw new Error("usage: bun qa-loopback-print.mjs <path-to-mhc>");
const { server, baseUrl } = startLoopback();
const home = mkdtempSync(join(tmpdir(), "maho-print-qa-"));
const agent = writeOfflineAgent(home, baseUrl);
markOnboardingComplete(home);

let exit = 0;
try {
	const run = async () => {
		const child = Bun.spawn([binary, "-p", "--offline", "--no-session", "--no-tools", "--no-skills", "--no-prompt-templates", "--model", "offline/offline", "deterministic loopback fixture"], {
			cwd: home, stdin: "ignore", env: { HOME: home, MAHO_CODING_AGENT_DIR: agent, PATH: process.env.PATH }, stdout: "pipe", stderr: "pipe",
		});
		const [stdout, stderr, exitCode] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
		return { exitCode, stdout, stderr };
	};
	const first = await run();
	const second = await run();
	const firstOut = first.stdout;
	const secondOut = second.stdout;
	console.log(JSON.stringify({ firstExit: first.exitCode, secondExit: second.exitCode, firstOut, secondOut, identical: firstOut === secondOut }));
	if (first.exitCode !== 0) throw new Error(`first print exit ${first.exitCode}: ${first.stderr}`);
	if (firstOut !== `${REPLY}\n`) throw new Error(`unexpected print output: ${JSON.stringify(firstOut)}`);
	if (!(second.exitCode === 0 && firstOut === secondOut)) throw new Error("print output was not deterministic");
	console.log("LOOPBACK_PRINT_PASS");
} catch (error) {
	console.error(`LOOPBACK_PRINT_FAIL: ${error.message}`);
	exit = 1;
} finally {
	server.stop(true);
	rmSync(home, { recursive: true, force: true });
	console.log("PRINT_QA_HOME_REMOVED");
}
process.exit(exit);
