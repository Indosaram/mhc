// Real `mhc import-omo` against an isolated HOME: success copies bytes; a second run without
// --force exits 1 with the destination hash unchanged; --force overwrites with the new source.
// Usage: bun qa-import-omo.mjs <path-to-mhc>
import { mkdtempSync, mkdirSync, rmSync, writeFileSync, readFileSync } from "node:fs";
import { createHash } from "node:crypto";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { markOnboardingComplete } from "./qa-loopback-lib.mjs";

const binary = process.argv[2];
if (!binary) throw new Error("usage: bun qa-import-omo.mjs <path-to-mhc>");
const hash = (bytes) => createHash("sha256").update(bytes).digest("hex");

const root = mkdtempSync(join(tmpdir(), "maho-import-qa-"));
const home = join(root, "home");
const source = join(root, "source");
mkdirSync(join(source, "sessions/project"), { recursive: true });
mkdirSync(home, { recursive: true });
markOnboardingComplete(home);
const files = ["settings.json", "models.json", "keybindings.json", "auth.json", "sessions/project/session.jsonl"];
for (const path of files) writeFileSync(join(source, path), "{}\n");

const run = (extra) => Bun.spawnSync([binary, "import-omo", "--from", source, ...extra], {
	cwd: home, env: { HOME: home, PATH: process.env.PATH }, stdout: "pipe", stderr: "pipe",
});
const target = join(home, ".maho/agent");
const snapshot = () => files.map((path) => hash(readFileSync(join(target, path))));

let exit = 0;
try {
	const first = run([]);
	if (first.exitCode !== 0) throw new Error(`first import exit ${first.exitCode}: ${first.stderr}`);
	const afterFirst = snapshot();
	console.log(JSON.stringify({ step: "first", exit: first.exitCode, stdout: first.stdout.toString().trim(), hashes: afterFirst }));

	writeFileSync(join(source, "settings.json"), "changed source\n");
	const repeated = run([]);
	if (repeated.exitCode !== 1) throw new Error(`repeat import exit ${repeated.exitCode} (expected 1): ${repeated.stderr}`);
	const afterRepeat = snapshot();
	const unchanged = JSON.stringify(afterRepeat) === JSON.stringify(afterFirst);
	console.log(JSON.stringify({ step: "repeat-no-force", exit: repeated.exitCode, unchanged, hashes: afterRepeat }));
	if (!unchanged) throw new Error("repeat import without --force changed the destination");

	const forced = run(["--force"]);
	if (forced.exitCode !== 0) throw new Error(`forced import exit ${forced.exitCode}: ${forced.stderr}`);
	const afterForce = snapshot();
	const overwritten = afterForce[0] === hash(Buffer.from("changed source\n")) && afterForce[0] !== afterFirst[0];
	console.log(JSON.stringify({ step: "force", exit: forced.exitCode, overwritten, hashes: afterForce }));
	if (!overwritten) throw new Error("--force did not overwrite the changed settings.json");
	console.log("IMPORT_OMO_PASS");
} catch (error) {
	console.error(`IMPORT_OMO_FAIL: ${error.message}`);
	exit = 1;
} finally {
	rmSync(root, { recursive: true, force: true });
	console.log("IMPORT_QA_HOME_REMOVED");
}
process.exit(exit);
