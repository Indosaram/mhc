// Compares the real `mhc --help` flag SET against the pinned senpi `printHelp` flag SET.
// Sets only: a count is reported but never asserted (the upstream "49" is not a target).
// Usage: bun qa-help-flags.mjs <path-to-mhc>
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { markOnboardingComplete } from "./qa-loopback-lib.mjs";

const binary = process.argv[2];
if (!binary) throw new Error("usage: bun qa-help-flags.mjs <path-to-mhc>");
const senpi = process.env.SENPI_SRC ?? "/home/indo/code/senpi";

const home = mkdtempSync(join(tmpdir(), "maho-help-qa-"));
markOnboardingComplete(home);
let code, text, stderr;
try {
	const child = Bun.spawn([binary, "--help"], {
		cwd: home,
		env: { HOME: home, MAHO_ENABLE_GROK_NEO: "1", PATH: process.env.PATH },
		stdout: "pipe", stderr: "pipe",
	});
	[text, stderr, code] = await Promise.all([new Response(child.stdout).text(), new Response(child.stderr).text(), child.exited]);
} finally {
	rmSync(home, { recursive: true, force: true });
	console.log("HELP_QA_HOME_REMOVED");
}
if (code !== 0) throw new Error(`mhc --help exit ${code}: ${stderr}`);

const { printHelp } = await import(`${senpi}/packages/coding-agent/src/cli/args.ts`);
const lines = [];
const original = console.log;
console.log = (...args) => lines.push(args.join(" "));
try { printHelp([], true); } finally { console.log = original; }

const flags = (value) => [...new Set(value.match(/--[a-z][a-z0-9-]*/g) ?? [])].sort();
const actual = flags(text);
const expected = flags(lines.join("\n"));
const missing = expected.filter((flag) => !actual.includes(flag));
const extra = actual.filter((flag) => !expected.includes(flag));
console.log(JSON.stringify({ nativeExit: code, nativeFlags: actual.length, upstreamFlags: expected.length, missing, extra }, null, 2));
if (missing.length || extra.length) throw new Error(`help flag set mismatch: missing=${missing.join(",")} extra=${extra.join(",")}`);
console.log("HELP_FLAG_SET_MATCH");
