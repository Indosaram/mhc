#!/usr/bin/env bun
// Package a native distribution: stage the built `mhc` binary beside its binary-sibling runtime
// resources, retain the licenses, and write a hash manifest that can be re-verified.
//
//   bun tools/package-native.mjs --binary <path/to/mhc> --output <staging-dir>
//   bun tools/package-native.mjs --verify-only <staging-dir>
//   bun tools/package-native.mjs --self-test
//
// One product ships: the MIT-licensed native port. Every staged Rust crate, skill and sibling binary
// is MIT- or Apache-2.0-licensed, so no SUL-1.0 text is retained and `licenses/` never carries one.
//
// The staged layout is exactly what the native runtime resolves at startup:
//
//   <staging>/mhc             the payload CLI binary (runs from R/versions/<version>/ once installed)
//   <staging>/mhc-launcher    the stable launcher: installers copy it to the install root as `mhc`; an update replaces it only when the package carries a different one, and puts the old one back when that fails
//   <staging>/mhc-lsp         the native LSP daemon binary (packaged_runtime_defaults: exe sibling)
//   <staging>/mhc-ast-grep    the native ast-grep MCP server (AstGrepComponent entry: exe sibling)
//   <staging>/mhc-git-bash    the git-bash MCP sibling (exe sibling)
//   <staging>/ast-grep-mcp, <staging>/lsp-daemon, <staging>/omo-git-bash
//                             legacy-name copies of the three MIT siblings above so <= v2026.11.29
//                             installs pass their own `mhc update` manifest validation across the rename
//   <staging>/senpi-desktop-engine  the native desktop engine binary (desktop-service child entry: exe sibling)
//   <staging>/skills/<name>/  the builtin skills (builtin_skills_root: exe parent + "skills")
//   <staging>/skills/browser/runtime/omowright/  the browser skill's materialized engine runtime
//                            (staged from --omowright-runtime, never committed)
//   <staging>/omo.schema.json the published config JSON Schema (native projection of the config schema)
//   <staging>/licenses/       retained license texts
//   <staging>/manifest.json   per-file sha256, sizes, modes, versions, pins and the staged skill source
//
// The ast-grep MCP entry is the workspace's own `mhc-ast-grep` binary, which `cargo build --workspace
// --bins` emits beside `mhc`; nothing is downloaded and no placeholder is written.
//
// The staged skill set is the repository-owned overlay `assets/omo-latest` (or --latest-assets): it
// declares its own latest commit, its complete skill selection and each owned skill's exact file
// list. No host checkout is consulted for skills, so a host path cannot silently contribute assets;
// PINS.md is never updated by staging.
//
// Every binary sibling is REQUIRED: an absent sibling refuses the delivery, and verify() enforces the
// declared sibling in the staged manifest. A package without them loses the LSP daemon, the
// ast-grep server, the git-bash server or the computer-use surface, so none is optional and none is
// written as a placeholder. Each sibling's source path and sha256 are recorded.
//
// The browser skill's engine runtime (upstream `skills/browser/runtime/omowright/`: the bundled
// omowright entry, its page bundle and the materializer manifest) is build-materialized and never
// committed, so staging REQUIRES --omowright-runtime <dir> and records the runtime's own manifest
// identity (omowright version, source digest, immutable commit) plus the sha256 of every staged
// runtime file. A content-only `browser` tree is refused: without the runtime,
// `skills/browser/scripts/omowright.mjs` throws "omowright is not staged in this skill".
//
// The manifest's `versions.mhc` is the real build version of the payload CLI (what `mhc --version`
// prints, i.e. MHC_BUILD_VERSION at build time): it is read by running the staged payload, or taken from
// --build-version when the payload cannot run on the packaging host. It is never read from Cargo.toml.
// Installers use it as the `versions/<version>/` directory name.
//
// Options:
//   --binary <path>        the built payload `mhc` executable (required unless --verify-only/--self-test)
//   --launcher-binary <p>  the built `mhc-launcher` executable to stage as `mhc-launcher` (default: <binary dir>/mhc-launcher)
//   --build-version <v>    build version of the payload (default: the output of `<binary> --version`)
//   --output <dir>         the staging directory to create (required unless --verify-only/--self-test)
//   --ast-grep-binary <p>  native ast-grep MCP sibling to stage as `mhc-ast-grep` (default: <binary dir>/mhc-ast-grep)
//   --repo-root <dir>      this checkout (default: the tree holding Cargo.toml + crates/)
//   --latest-assets <dir>  repository-owned latest overlay root (default: <repo-root>/assets/omo-latest)
//   --git-bash-binary <p>  git-bash MCP sibling to stage as `mhc-git-bash` (default: <binary dir>/mhc-git-bash)
//   --mhc-lsp-binary <p>   native LSP daemon sibling to stage as `mhc-lsp` (default: <binary dir>/mhc-lsp); --lsp-daemon-binary is an older alias
//   --desktop-engine-binary <p> native desktop engine sibling to stage as `senpi-desktop-engine` (default: <binary dir>/senpi-desktop-engine)
//   --omowright-runtime <p>  materialized browser engine runtime directory to stage (required)
//   --schema <path>        published config JSON Schema to stage (default: <repo-root>/assets/omo.schema.json)
//   --force                overwrite an existing non-empty staging directory
//   --verify-only <dir>    verify an existing staging directory against its manifest
//   --refresh-executables <dir>  recompute manifest.executables hashes/sizes/modes after in-place code signing, then verify
//   --self-test            run the deterministic fixture self-test, and check the skill files of this
//                          checkout's assets/omo-latest against its manifest
//
// The script never writes to a real install path: --output is mandatory and must be named
// explicitly, so nothing is staged unless an operator asks for it. Exit 0 = pass, 1 = failure,
// 2 = usage error.
import { createHash } from "node:crypto";
import { existsSync } from "node:fs";
import { chmod, copyFile, mkdir, mkdtemp, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { homedir, tmpdir } from "node:os";
import { dirname, join, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));

const MANIFEST_NAME = "manifest.json";
const SKILLS_DIR = "skills";
const CONDITIONAL_SKILLS_DIR = "skills-conditional";
const X_SEARCH_SKILL_SOURCE = "crates/maho-x-search/skill/x-search/SKILL.md";
const LICENSES_DIR = "licenses";
// Windows executables carry `.exe`; the runtime resolves every sibling by that platform name.
const EXE_SUFFIX = process.platform === "win32" ? ".exe" : "";
const CLI_BINARY_NAME = `mhc${EXE_SUFFIX}`;
const LAUNCHER_NAME = `mhc-launcher${EXE_SUFFIX}`;
const BUILD_VERSION_PATTERN = /^[A-Za-z0-9][A-Za-z0-9._+-]{0,127}$/;
const AST_GREP_MCP_NAME = `mhc-ast-grep${EXE_SUFFIX}`;
const LSP_DAEMON_NAME = `mhc-lsp${EXE_SUFFIX}`;
const SCHEMA_VERSION = 1;

// The published config JSON Schema. `assets/omo.schema.json` is the native projection of the
// harness-neutral config schema; it is staged beside the binary so an installed distribution ships
// the schema without needing cargo. The committed asset is the source of record -- the generator
// that produced it was removed with the OmO composition root, so a regeneration is a separate task
// and the shipped bytes are taken as-is. `--schema` overrides the source path for a build that
// regenerates it.
const SCHEMA_ASSET_NAME = "omo.schema.json";
const SCHEMA_ASSET_SOURCE = `assets/${SCHEMA_ASSET_NAME}`;

// Binary sibling: the git-bash MCP server. Upstream ships it as `packages/git-bash-mcp`, and the
// native port `crates/maho-git-bash` emits `mhc-git-bash`. It is staged from `--git-bash-binary` only
// (the single git-bash flag, no aliases), and its source path + sha256 are recorded in the manifest
// (no guess, no placeholder).
const GIT_BASH_MCP_NAME = `mhc-git-bash${EXE_SUFFIX}`;

// Binary sibling: the native desktop engine. The desktop-service child looks for
// `senpi-desktop-engine` beside the running executable, so a package without it loses the computer-use
// surface. It is staged from `--desktop-engine-binary` (default: <binary dir>/senpi-desktop-engine) and
// is REQUIRED: an absent sibling refuses staging, and verify() enforces the declared sibling in the
// staged manifest (absent means no sibling and no placeholder).
const DESKTOP_ENGINE_NAME = `senpi-desktop-engine${EXE_SUFFIX}`;

// Pre-2026.12.03 installs (up through v2026.11.29) run their own `mhc update` validator before
// switching to a new package and hardcode these legacy sibling executable names as required regular
// files in `manifest.executables` (symlinks are rejected by archive extraction and validation).
// Stage each legacy name as a copy of its cleanroom MIT replacement so existing installs on Linux,
// macOS and Windows can self-update cleanly across the rename.
const LEGACY_SIBLING_ALIASES = [
	{ legacy: `ast-grep-mcp${EXE_SUFFIX}`, replacement: AST_GREP_MCP_NAME },
	{ legacy: `lsp-daemon${EXE_SUFFIX}`, replacement: LSP_DAEMON_NAME },
	{ legacy: `omo-git-bash${EXE_SUFFIX}`, replacement: GIT_BASH_MCP_NAME },
];

// The browser skill's engine runtime. Upstream materializes it at build/prepack time from the root
// `omowright` devDependency into `skills/browser/runtime/omowright/` (gitignored, shipped through the
// skill's .npmignore); the repository holds no committed copy. The selected latest staging therefore
// takes it from an explicit `--omowright-runtime <dir>` and refuses a content-only browser tree.
const BROWSER_SKILL_NAME = "browser";
const BROWSER_RUNTIME_REL_DIR = "runtime/omowright";
const BROWSER_RUNTIME_MANIFEST = "manifest.json";
const BROWSER_RUNTIME_FILES = ["index.js", "page-bundle.js", BROWSER_RUNTIME_MANIFEST];
const BROWSER_RUNTIME_TARGET_DIR = `${SKILLS_DIR}/${BROWSER_SKILL_NAME}/${BROWSER_RUNTIME_REL_DIR}`;

// The repository-owned latest asset overlay, relative to the repository root. No host checkout is
// ever consulted for skills, so the overlay is the single source of staged skill files.
const LATEST_ASSETS_DIR = "assets/omo-latest";
const LATEST_MANIFEST_NAME = "manifest.json";

// Provenance the manifest must record: the senpi revision, a full 40-hex commit read from PINS.md at
// stage time. verify() enforces this key and the commit format from the manifest alone, so a staged
// directory verifies without resolving any host path.
const PIN_KEYS = ["senpi"];
const COMMIT_PATTERN = /^[0-9a-f]{40}$/;

// License texts retained with the staged runtime: MIT covers the port, Apache-2.0 the frontend
// skill's upstream references and notices. No SUL-1.0 text exists to retain. Additional third-party
// and runtime dependency licenses are retained with collision-free names.
export const LICENSE_FILES = [
	{ name: "MIT.txt", source: "LICENSES/MIT.txt" },
	{ name: "LICENSE", source: "LICENSE" },
	{ name: "THIRD_PARTY_LICENSES.md", source: "THIRD_PARTY_LICENSES.md" },
	{ name: "maho-ext-webfetch-LICENSE-READABILITY.txt", source: "crates/builtins/maho-ext-webfetch/LICENSE-READABILITY.txt" },
	{ name: "maho-ext-webfetch-LICENSE-TURNDOWN.txt", source: "crates/builtins/maho-ext-webfetch/LICENSE-TURNDOWN.txt" },
	{ name: "maho-ext-webfetch-LICENSE-HTMLPARSER2.txt", source: "crates/builtins/maho-ext-webfetch/LICENSE-HTMLPARSER2.txt" },
	{ name: "maho-ext-omo-zcode-oauth-LICENSE", source: "crates/extensions/maho-ext-omo-zcode-oauth/LICENSE" },
	{ name: "maho-ext-pi-webfetch-THIRD_PARTY_NOTICES.md", source: "crates/extensions/maho-ext-pi-webfetch/THIRD_PARTY_NOTICES.md" },
	{ name: "maho-ext-pi-rules-THIRD_PARTY_NOTICES.md", source: "crates/extensions/maho-ext-pi-rules/THIRD_PARTY_NOTICES.md" },
	{ name: "frontend-LICENSE-Apache-2.0.txt", source: "assets/omo-latest/skills/frontend/LICENSE-Apache-2.0.txt" },
	{ name: "ast-grep-LICENSE", source: "assets/omo-latest/skills/ast-grep/LICENSE" },
	{ name: "node-omowright-LICENSE", source: "LICENSES/node/omowright-LICENSE" },
	{ name: "node-ws-LICENSE", source: "LICENSES/node/ws-LICENSE" },
	{ name: "node-zod-LICENSE", source: "LICENSES/node/zod-LICENSE" },
];

// The staged package retains only MIT text and the notices of the code it ships: no SUL-1.0 text
// and no notices for assets that are not staged.
// Mirrors sync-skills.mjs `shouldCopySkillSource`: build and test debris never reaches a distribution.
const IGNORED_DIR_NAMES = new Set([".git", ".omo", ".mypy_cache", ".pytest_cache", ".ruff_cache", "__pycache__", "node_modules"]);
const IGNORED_FILE_NAMES = new Set([".gitignore", ".npmignore", "pyrightconfig.json", "openai.yaml"]);

function usage() {
	console.log(`usage: bun tools/package-native.mjs --binary <mhc> --output <dir> [--launcher-binary <path>] [--build-version <v>] [--git-bash-binary <path>] [--desktop-engine-binary <path>] [--repo-root <dir>] [--schema <path>] --omowright-runtime <dir> [--latest-assets <dir>] [--force]
       bun tools/package-native.mjs --verify-only <dir>
       bun tools/package-native.mjs --refresh-executables <dir>
       bun tools/package-native.mjs --self-test`);
}

function usageError(message) {
	console.error(`package-native: ${message}`);
	usage();
	process.exit(2);
}

// ---------- hashing and copying ----------

async function sha256(path) {
	const hash = createHash("sha256");
	hash.update(await readFile(path));
	return hash.digest("hex");
}

function modeString(mode) {
	return `0${(mode & 0o777).toString(8).padStart(3, "0")}`;
}

// Test directories (`test`, `tests`, `__tests__`, `*_test`) are source-only at any depth inside a
// skill; only a skill's own top-level `test/` or `tests/` ships. Applied to skill trees only, where
// relPath is relative to the skill directory.
const TEST_DIR_NAME = /^(?:tests?|__tests__|.+_test)$/;
const SHIPPED_TOP_LEVEL_TEST_DIRS = new Set(["test", "tests"]);

function shouldSkipEntry(relPath, name, isDirectory, skillTree) {
	if (isDirectory) {
		if (IGNORED_DIR_NAMES.has(name)) return true;
		if (!skillTree) return false;
		const segments = relPath.split("/");
		return segments.some((segment, index) => TEST_DIR_NAME.test(segment) && !(index === 0 && SHIPPED_TOP_LEVEL_TEST_DIRS.has(segment)));
	}
	if (IGNORED_FILE_NAMES.has(name)) return true;
	return name.endsWith(".test.ts") || name.endsWith(".pyc");
}

/** Every copied regular file under `root`, as sorted POSIX-style relative paths (symlinks are skipped). `skillTree` marks `root` as one skill's directory, which also drops its nested test directories. */
async function listFiles(root, { skillTree = false } = {}) {
	const files = [];
	async function visit(rel) {
		const entries = await readdir(join(root, rel), { withFileTypes: true });
		entries.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
		for (const entry of entries) {
			const child = rel === "" ? entry.name : `${rel}/${entry.name}`;
			if (entry.isDirectory()) {
				if (shouldSkipEntry(child, entry.name, true, skillTree)) continue;
				await visit(child);
			} else if (entry.isFile() && !shouldSkipEntry(child, entry.name, false, skillTree)) {
				files.push(child);
			}
		}
	}
	await visit("");
	return files;
}

/** Copies the filtered tree, preserving each file's mode; returns the copied relative paths. */
async function copyTree(sourceRoot, destRoot, options = {}) {
	const files = await listFiles(sourceRoot, options);
	for (const rel of files) {
		const source = join(sourceRoot, rel);
		const destination = join(destRoot, rel);
		await mkdir(dirname(destination), { recursive: true });
		await copyFile(source, destination);
		await chmod(destination, (await stat(source)).mode & 0o777);
	}
	return files;
}

async function copyExecutable(source, destination) {
	await copyFile(source, destination);
	await chmod(destination, 0o755);
}

// ---------- source readers ----------

/** Normalizes a build version to the string `mhc --version` prints, without a leading `v`. */
function normalizeBuildVersion(raw, source) {
	const text = String(raw ?? "").replace(/\r/g, "").trim();
	const version = text.startsWith("v") || text.startsWith("V") ? text.slice(1) : text;
	if (!BUILD_VERSION_PATTERN.test(version)) throw new Error(`${source} did not yield a usable build version (got ${JSON.stringify(text.slice(0, 80))})`);
	return version;
}

/** The real build version of the payload: its own `--version` output, bounded by a timeout. */
async function payloadBuildVersion(binary) {
	let child;
	try {
		child = Bun.spawn([binary, "--version"], { stdout: "pipe", stderr: "ignore", stdin: "ignore" });
	} catch (error) {
		throw new Error(`cannot run ${binary} --version to read the build version (pass --build-version for a payload that cannot run here): ${error.message}`);
	}
	const timer = setTimeout(() => child.kill(), 30000);
	try {
		const [stdout, code] = await Promise.all([new Response(child.stdout).text(), child.exited]);
		if (code !== 0) throw new Error(`${binary} --version exited with ${code}`);
		return normalizeBuildVersion(stdout, `${binary} --version`);
	} finally {
		clearTimeout(timer);
	}
}

async function parseWorkspaceVersion(repoRoot) {
	const cargo = await readFile(join(repoRoot, "Cargo.toml"), "utf8");
	const match = cargo.match(/\[workspace\.package\][\s\S]*?\nversion\s*=\s*"([^"]+)"/);
	return match === null ? null : match[1];
}

/** Reads the expected source pin from PINS.md (`| senpi | short | full | location |`). */
async function parsePins(repoRoot) {
	const pins = { senpi: null };
	const path = join(repoRoot, "PINS.md");
	if (!existsSync(path)) return pins;
	for (const line of (await readFile(path, "utf8")).split("\n")) {
		const cells = line.split("|").map((cell) => cell.trim());
		if (cells.length < 5) continue;
		if (cells[1] === "senpi") pins.senpi = cells[3];
	}
	return pins;
}

/**
 * Provenance errors for the expected pin and the repository-owned overlay identity. The pin must be a
 * full commit, and the overlay's declared latest commit must be a full commit that is not a different
 * checkout's pin passed off as the latest source: an overlay may sit exactly at its declared pin (an
 * overlay synced at the pin records `pinCommit`), but it may never declare one commit and claim
 * another as the pin. Shared by stage (checked before the destination is cleared, so a bad pin cannot
 * destroy an existing stage) and verify (checked from the manifest alone, without resolving a host
 * path).
 */
function provenanceErrors(pins, sources) {
	const errors = [];
	for (const key of PIN_KEYS) {
		const pin = pins?.[key];
		if (typeof pin !== "string" || !COMMIT_PATTERN.test(pin)) errors.push(`pin ${key} must be a full 40-hex commit (found ${JSON.stringify(pin)})`);
	}
	const latest = sources?.latestAssets;
	if (latest === null || typeof latest !== "object") {
		errors.push("sources.latestAssets must record the repository-owned latest asset overlay");
	} else {
		if (typeof latest.commit !== "string" || !COMMIT_PATTERN.test(latest.commit)) {
			errors.push(`latestAssets.commit must be a full 40-hex commit (found ${JSON.stringify(latest.commit)})`);
		}
		if (latest.pinCommit !== undefined && latest.pinCommit !== null) {
			if (typeof latest.pinCommit !== "string" || !COMMIT_PATTERN.test(latest.pinCommit)) {
				errors.push(`latestAssets.pinCommit must be a full 40-hex commit (found ${JSON.stringify(latest.pinCommit)})`);
			} else if (latest.pinCommit !== latest.commit) {
				errors.push(`latestAssets.pinCommit ${latest.pinCommit} disagrees with the overlay commit ${latest.commit}: the overlay must record the source it actually holds`);
			}
		}
		if (typeof latest.root !== "string" || latest.root.length === 0) errors.push("latestAssets.root must name the repository-owned overlay root");
		if (typeof latest.manifest !== "string" || latest.manifest.length === 0) errors.push("latestAssets.manifest must name the repository-owned overlay manifest");
	}
	return errors;
}

// ---------- path resolution ----------

function resolveRepoRoot(explicit) {
	if (explicit) return resolve(explicit);
	let directory = here;
	for (;;) {
		if (existsSync(join(directory, "Cargo.toml")) && existsSync(join(directory, "crates"))) return directory;
		const parent = dirname(directory);
		if (parent === directory) break;
		directory = parent;
	}
	throw new Error("could not locate the repository root (Cargo.toml + crates/); pass --repo-root");
}

/**
 * Reads the repository-owned latest overlay manifest. The overlay is the only skill source, so it must
 * prove its own identity: the latest commit, the complete selection, the names it retires and each
 * owned skill's exact file list. Nothing here reads a pinned checkout, so a host path cannot silently
 * contribute assets.
 */
async function readLatestOverlay(latestAssetsRoot) {
	const manifestPath = join(latestAssetsRoot, LATEST_MANIFEST_NAME);
	if (!existsSync(manifestPath)) throw new Error(`repository-owned latest overlay manifest not found: ${manifestPath}`);
	let overlay;
	try {
		overlay = JSON.parse(await readFile(manifestPath, "utf8"));
	} catch (error) {
		throw new Error(`latest overlay manifest is not valid JSON: ${error.message}`);
	}
	if (overlay === null || typeof overlay !== "object" || Array.isArray(overlay)) throw new Error(`latest overlay manifest is not an object: ${manifestPath}`);
	if (typeof overlay.commit !== "string" || !COMMIT_PATTERN.test(overlay.commit)) {
		throw new Error(`latest overlay manifest commit must be a full 40-hex commit (found ${JSON.stringify(overlay.commit)})`);
	}
	const selection = Array.isArray(overlay.selection) ? overlay.selection.filter((name) => typeof name === "string") : [];
	if (selection.length === 0) throw new Error(`latest overlay manifest declares no selection: ${manifestPath}`);
	const retired = Array.isArray(overlay.retired) ? overlay.retired.filter((name) => typeof name === "string") : [];
	const overlap = retired.filter((name) => selection.includes(name));
	if (overlap.length > 0) throw new Error(`latest overlay selection and retired list overlap: ${overlap.join(", ")}`);
	const declared = overlay.skills !== null && typeof overlay.skills === "object" && !Array.isArray(overlay.skills) ? overlay.skills : {};
	// The browser skill's engine runtime is build-materialized, so the overlay must declare its
	// immutable upstream identity (package + commit) and the exact runtime files; staging then
	// requires an explicit runtime directory that proves that same identity.
	let browserRuntime = null;
	if (overlay.browserRuntime !== undefined && overlay.browserRuntime !== null) {
		const runtime = overlay.browserRuntime;
		if (typeof runtime !== "object" || Array.isArray(runtime)) throw new Error(`latest overlay browserRuntime is not an object: ${manifestPath}`);
		if (runtime.skill !== BROWSER_SKILL_NAME) throw new Error(`latest overlay browserRuntime.skill must be ${JSON.stringify(BROWSER_SKILL_NAME)} (found ${JSON.stringify(runtime.skill)})`);
		if (runtime.targetDir !== BROWSER_RUNTIME_TARGET_DIR) throw new Error(`latest overlay browserRuntime.targetDir must be ${JSON.stringify(BROWSER_RUNTIME_TARGET_DIR)} (found ${JSON.stringify(runtime.targetDir)})`);
		if (typeof runtime.materializer !== "string" || runtime.materializer.length === 0) throw new Error("latest overlay browserRuntime must name the repository-owned materializer that produced the runtime");
		const dependency = runtime.dependency;
		if (dependency === null || typeof dependency !== "object" || dependency.name !== "omowright" || typeof dependency.commit !== "string" || !COMMIT_PATTERN.test(dependency.commit)) {
			throw new Error("latest overlay browserRuntime.dependency must record the omowright package and a full 40-hex commit");
		}
		browserRuntime = {
			skill: runtime.skill,
			targetDir: runtime.targetDir,
			materializer: runtime.materializer,
			dependency: {
				name: dependency.name,
				spec: typeof dependency.spec === "string" ? dependency.spec : null,
				commit: dependency.commit,
				version: typeof dependency.version === "string" ? dependency.version : null,
			},
		};
	}
	if (overlay.pinCommit !== undefined && (typeof overlay.pinCommit !== "string" || !COMMIT_PATTERN.test(overlay.pinCommit))) {
		throw new Error(`latest overlay manifest pinCommit must be a full 40-hex commit (found ${JSON.stringify(overlay.pinCommit)})`);
	}
	return {
		root: latestAssetsRoot,
		manifestPath,
		commit: overlay.commit,
		pinCommit: overlay.pinCommit ?? null,
		names: [...new Set(selection)].sort(),
		retired,
		declared,
		browserRuntime,
		versions: {
			omoSenpi: typeof overlay.versions?.omoSenpi === "string" ? overlay.versions.omoSenpi : null,
			sharedSkills: typeof overlay.versions?.sharedSkills === "string" ? overlay.versions.sharedSkills : null,
		},
	};
}

/**
 * Resolves each selected latest skill to its repository-owned overlay directory. The on-disk file set
 * must equal the overlay manifest's declaration for that skill: a partial or extra tree is refused
 * rather than shipped short, so the overlay can never publish a silently truncated skill.
 */
async function resolveLatestSkillSources(overlay) {
	const resolved = new Map();
	const errors = [];
	for (const name of overlay.names) {
		const directory = join(overlay.root, SKILLS_DIR, name);
		if (!existsSync(join(directory, "SKILL.md"))) {
			errors.push(`missing skill tree: ${LATEST_ASSETS_DIR}/${SKILLS_DIR}/${name}`);
			continue;
		}
		const declared = overlay.declared[name];
		if (!Array.isArray(declared) || declared.length === 0) {
			errors.push(`skill ${name} has no declared file list in ${LATEST_MANIFEST_NAME}`);
			continue;
		}
		const declaredPaths = declared.map((entry) => (entry !== null && typeof entry === "object" ? entry.path : null));
		if (declaredPaths.some((path) => typeof path !== "string" || path.length === 0)) {
			errors.push(`skill ${name} declares an entry without a path`);
			continue;
		}
		const onDisk = [...(await listFiles(directory, { skillTree: true }))].sort();
		const declaredSorted = [...declaredPaths].sort();
		if (declaredSorted.join("\n") !== onDisk.join("\n")) {
			errors.push(`skill ${name} file set differs from its declaration: on-disk=[${onDisk.join(", ")}] declared=[${declaredSorted.join(", ")}]`);
			continue;
		}
		// A declared size and sha256 bind the shipped bytes to the recorded identity. A mismatch is a
		// corrupted or stale overlay and refuses the run; a missing value is simply not yet bound.
		const mismatched = [];
		for (const entry of declared) {
			const file = join(directory, entry.path);
			const staleSize = typeof entry.bytes === "number" && (await stat(file)).size !== entry.bytes;
			const bound = typeof entry.sha256 === "string" && /^[0-9a-f]{64}$/.test(entry.sha256);
			if (staleSize || (bound && (await sha256(file)) !== entry.sha256)) mismatched.push(entry.path);
		}
		if (mismatched.length > 0) {
			errors.push(`skill ${name} files disagree with their recorded bytes or sha256: ${mismatched.join(", ")}`);
			continue;
		}
		resolved.set(name, { directory, root: `${LATEST_ASSETS_DIR}/${SKILLS_DIR}` });
	}
	if (errors.length > 0) throw new Error(`latest overlay is incomplete:\n  ${errors.join("\n  ")}`);
	return resolved;
}

/**
 * Resolves the browser skill's materialized engine runtime. The repository holds no committed copy
 * (upstream gitignores `skills/browser/runtime/omowright`), so the selected latest staging requires
 * an explicit `--omowright-runtime <dir>` and refuses a content-only browser tree. The runtime's own
 * manifest must carry the immutable identity the overlay declares (upstream package + commit), so a
 * foreign or stale runtime cannot be staged silently.
 */
async function resolveBrowserRuntime(overlay, explicit) {
	const declared = overlay.browserRuntime;
	if (declared === null) return null;
	if (!overlay.names.includes(declared.skill)) {
		throw new Error(`latest overlay declares a ${declared.skill} runtime but does not select the ${declared.skill} skill`);
	}
	if (explicit === undefined || explicit === null) {
		throw new Error(`--skill-source latest ships the ${declared.skill} skill engine and requires --omowright-runtime <materialized runtime dir>; materialize it with \`node ${declared.materializer} --source <omowright checkout> --target <dir>\``);
	}
	const directory = resolve(explicit);
	if (!existsSync(directory) || !(await stat(directory)).isDirectory()) throw new Error(`--omowright-runtime is not a directory: ${directory}`);
	for (const file of BROWSER_RUNTIME_FILES) {
		const candidate = join(directory, file);
		if (!existsSync(candidate) || !(await stat(candidate)).isFile()) throw new Error(`--omowright-runtime is missing ${file}: ${candidate}`);
	}
	let runtimeManifest;
	try {
		runtimeManifest = JSON.parse(await readFile(join(directory, BROWSER_RUNTIME_MANIFEST), "utf8"));
	} catch (error) {
		throw new Error(`--omowright-runtime manifest is not valid JSON: ${error.message}`);
	}
	if (runtimeManifest === null || typeof runtimeManifest !== "object" || Array.isArray(runtimeManifest)) {
		throw new Error(`--omowright-runtime manifest is not an object: ${directory}`);
	}
	if (typeof runtimeManifest.version !== "string" || runtimeManifest.version.length === 0) throw new Error(`--omowright-runtime manifest records no omowright version: ${directory}`);
	if (typeof runtimeManifest.sourceDigest !== "string" || !/^[0-9a-f]{64}$/.test(runtimeManifest.sourceDigest)) throw new Error(`--omowright-runtime manifest records no 64-hex sourceDigest: ${directory}`);
	if (typeof runtimeManifest.commit !== "string" || !COMMIT_PATTERN.test(runtimeManifest.commit)) throw new Error(`--omowright-runtime manifest records no full omowright commit: ${directory}`);
	if (runtimeManifest.commit !== declared.dependency.commit) {
		throw new Error(`--omowright-runtime was materialized from omowright ${runtimeManifest.commit}, not the overlay-declared commit ${declared.dependency.commit}`);
	}
	return { directory, version: runtimeManifest.version, sourceDigest: runtimeManifest.sourceDigest };
}

async function fileEntry(output, relPath, source) {
	const absolute = join(output, relPath);
	const info = await stat(absolute);
	return { path: relPath, source, sha256: await sha256(absolute), size: info.size, mode: modeString(info.mode) };
}

// ---------- staging ----------

export async function stage(options) {
	const binary = resolve(options.binary);
	if (!existsSync(binary) || !(await stat(binary)).isFile()) throw new Error(`--binary is not a regular file: ${binary}`);
	const launcher = resolve(options.launcherBinary ?? join(dirname(binary), LAUNCHER_NAME));
	if (!existsSync(launcher) || !(await stat(launcher)).isFile()) {
		throw new Error(`mhc launcher not found at ${launcher}: build the maho-cli bins (cargo build -p maho-cli --bins) so ${LAUNCHER_NAME} sits beside ${CLI_BINARY_NAME}, or pass --launcher-binary`);
	}
	const buildVersion = options.buildVersion ? normalizeBuildVersion(options.buildVersion, "--build-version") : await payloadBuildVersion(binary);
	const astGrepMcp = resolve(options.astGrepBinary ?? join(dirname(binary), AST_GREP_MCP_NAME));
	if (!existsSync(astGrepMcp) || !(await stat(astGrepMcp)).isFile()) {
		throw new Error(`native ast-grep server not found at ${astGrepMcp}: build the workspace bins (cargo build --workspace --bins) so ${AST_GREP_MCP_NAME} sits beside ${CLI_BINARY_NAME}, or pass --ast-grep-binary`);
	}
	// Sibling: the git-bash MCP server, required: the staged product ships it, so an absent sibling
	// refuses staging instead of silently producing a package without it.
	const gitBashMcp = resolve(options.gitBashBinary ?? join(dirname(binary), GIT_BASH_MCP_NAME));
	if (!existsSync(gitBashMcp) || !(await stat(gitBashMcp)).isFile()) {
		throw new Error(`git-bash MCP server not found at ${gitBashMcp}: build the workspace bins (cargo build --workspace --bins) so ${GIT_BASH_MCP_NAME} sits beside ${CLI_BINARY_NAME}, or pass --git-bash-binary`);
	}
	const defaultLspDaemon = join(dirname(binary), LSP_DAEMON_NAME);
	const lspDaemon = resolve(options.lspDaemonBinary ?? defaultLspDaemon);
	if (!existsSync(lspDaemon) || !(await stat(lspDaemon)).isFile()) {
		throw new Error(
			`native LSP daemon not found at ${lspDaemon}: build the workspace bins (cargo build --workspace --bins) so ${LSP_DAEMON_NAME} sits beside ${CLI_BINARY_NAME}, or pass --lsp-daemon-binary`,
		);
	}
	// Sibling: native desktop engine binary. The workspace crate `maho-senpi-desktop-engine` emits
	// `senpi-desktop-engine` beside `mhc`. Staged from `--desktop-engine-binary` or its default sibling
	// path `<binary dir>/senpi-desktop-engine`, and REQUIRED: an absent sibling refuses staging.
	const defaultDesktopEngine = join(dirname(binary), DESKTOP_ENGINE_NAME);
	const desktopEngine = resolve(options.desktopEngineBinary ?? defaultDesktopEngine);
	if (!existsSync(desktopEngine) || !(await stat(desktopEngine)).isFile()) {
		throw new Error(`desktop engine not found at ${desktopEngine}: build the workspace bins (cargo build --workspace --bins) so ${DESKTOP_ENGINE_NAME} sits beside ${CLI_BINARY_NAME}, or pass --desktop-engine-binary`);
	}
	// Refuse an unsafe or non-empty destination before anything is written. The destination is not
	// removed here: every input is resolved and read first, so a refused run leaves an existing
	// stage intact.
	const output = resolve(options.output);
	if (output === sep || output === resolve(homedir())) throw new Error(`refusing to stage into ${output}`);
	const outputExists = existsSync(output);
	if (outputExists && (await readdir(output)).length > 0 && !options.force) throw new Error(`staging directory is not empty: ${output} (pass --force to overwrite)`);

	// Resolve, read and validate every input before the destination is cleared: the staged skill source
	// (the repository-owned overlay), its complete skill set and sources, the license sources, and the
	// manifest provenance (versions, pins and the staged-source identity, whose shape and match are
	// checked here). A bad source, a missing skill, a missing license text or invalid provenance refuses
	// the run without destroying an existing stage. The destination is removed only once those inputs are
	// in hand; a copy failure after that point can still leave a partial directory, which verify() reports.
	const repoRoot = resolveRepoRoot(options.repoRoot);
	const xSearchSkill = join(repoRoot, X_SEARCH_SKILL_SOURCE);
	if (!existsSync(xSearchSkill) || !(await stat(xSearchSkill)).isFile()) {
		throw new Error(`conditional x-search skill not found at ${xSearchSkill}`);
	}
	// The skill source is the repository-owned overlay and nothing else: staging reads one committed
	// tree, so no host path can silently contribute a different file set.
	const overlay = await readLatestOverlay(resolve(options.latestAssets ?? join(repoRoot, LATEST_ASSETS_DIR)));
	const skillNames = overlay.names;
	const sources = await resolveLatestSkillSources(overlay);
	const browserRuntime = await resolveBrowserRuntime(overlay, options.omowrightRuntime);
	// The installed loader binds the staged tree by this root/env pair; recording it keeps the
	// overlay source identity, the complete staged content and the loader that resolves it together.
	const latestAssets = {
		root: overlay.root,
		commit: overlay.commit,
		// The pin the overlay declares it was synced against; lets an overlay synced exactly at the
		// pin say so explicitly instead of being mistaken for a drifted source.
		...(overlay.pinCommit === null ? {} : { pinCommit: overlay.pinCommit }),
		manifest: LATEST_MANIFEST_NAME,
		loader: { skillsRoot: SKILLS_DIR, env: "MAHO_SKILLS_ROOT" },
	};
	// The staged engine runtime, with the immutable upstream identity it was materialized from.
	if (browserRuntime !== null) {
		latestAssets.browserRuntime = {
			skill: BROWSER_SKILL_NAME,
			targetDir: BROWSER_RUNTIME_TARGET_DIR,
			materializer: overlay.browserRuntime.materializer,
			dependency: overlay.browserRuntime.dependency,
			version: browserRuntime.version,
			sourceDigest: browserRuntime.sourceDigest,
			files: BROWSER_RUNTIME_FILES.map((file) => `${BROWSER_RUNTIME_TARGET_DIR}/${file}`),
		};
	}
	const stagedSource = { latestAssets };
	const licenseSources = new Map();
	for (const license of LICENSE_FILES) {
		const source = join(repoRoot, license.source);
		if (!existsSync(source)) throw new Error(`license text missing from the checkout: ${license.source}`);
		licenseSources.set(license.name, source);
	}
	// The published config schema is a required shipped asset: it is resolved and validated here,
	// before the destination is cleared, so a missing asset refuses the run instead of destroying an
	// existing stage. --schema overrides the source path; the default is the committed asset.
	const schemaSource = resolve(options.schema ?? join(repoRoot, SCHEMA_ASSET_SOURCE));
	if (!existsSync(schemaSource) || !(await stat(schemaSource)).isFile()) {
		throw new Error(`published config schema not found at ${schemaSource} (or pass --schema)`);
	}
	const workspaceVersion = await parseWorkspaceVersion(repoRoot);
	const omoSenpiVersion = overlay.versions.omoSenpi;
	const sharedSkillsVersion = overlay.versions.sharedSkills;
	const pins = await parsePins(repoRoot);
	const provenance = provenanceErrors(pins, stagedSource);
	if (provenance.length > 0) throw new Error(`refusing to stage with invalid provenance:\n  ${provenance.join("\n  ")}`);

	if (outputExists) await rm(output, { recursive: true, force: true });

	await mkdir(join(output, SKILLS_DIR), { recursive: true });
	await mkdir(join(output, LICENSES_DIR), { recursive: true });

	const executables = [];
	await copyExecutable(binary, join(output, CLI_BINARY_NAME));
	executables.push(await fileEntry(output, CLI_BINARY_NAME, binary));
	await copyExecutable(launcher, join(output, LAUNCHER_NAME));
	executables.push(await fileEntry(output, LAUNCHER_NAME, launcher));
	await copyExecutable(astGrepMcp, join(output, AST_GREP_MCP_NAME));
	executables.push(await fileEntry(output, AST_GREP_MCP_NAME, astGrepMcp));
	await copyExecutable(gitBashMcp, join(output, GIT_BASH_MCP_NAME));
	executables.push(await fileEntry(output, GIT_BASH_MCP_NAME, gitBashMcp));
	await copyExecutable(lspDaemon, join(output, LSP_DAEMON_NAME));
	executables.push(await fileEntry(output, LSP_DAEMON_NAME, lspDaemon));
	await copyExecutable(desktopEngine, join(output, DESKTOP_ENGINE_NAME));
	executables.push(await fileEntry(output, DESKTOP_ENGINE_NAME, desktopEngine));
	const siblingSources = {
		[AST_GREP_MCP_NAME]: astGrepMcp,
		[LSP_DAEMON_NAME]: lspDaemon,
		[GIT_BASH_MCP_NAME]: gitBashMcp,
	};
	for (const { legacy, replacement } of LEGACY_SIBLING_ALIASES) {
		const source = siblingSources[replacement];
		await copyExecutable(source, join(output, legacy));
		executables.push(await fileEntry(output, legacy, source));
	}

	const licenses = [];
	for (const license of LICENSE_FILES) {
		const relPath = `${LICENSES_DIR}/${license.name}`;
		await mkdir(dirname(join(output, relPath)), { recursive: true });
		await copyFile(licenseSources.get(license.name), join(output, relPath));
		licenses.push(await fileEntry(output, relPath, license.source));
	}

	await copyFile(schemaSource, join(output, SCHEMA_ASSET_NAME));
	const schema = await fileEntry(output, SCHEMA_ASSET_NAME, options.schema ? schemaSource : SCHEMA_ASSET_SOURCE);

	const stagedNames = [...sources.keys()].sort();
	const skillFiles = [];
	for (const name of stagedNames) {
		const { directory, root } = sources.get(name);
		for (const rel of await copyTree(directory, join(output, SKILLS_DIR, name), { skillTree: true })) {
			skillFiles.push(await fileEntry(output, `${SKILLS_DIR}/${name}/${rel}`, `${root}/${name}/${rel}`));
		}
	}

	// The browser engine runtime is shipped beside its skill but is not part of the overlay's declared
	// per-skill file set (the repository holds no committed copy), so it is copied here and hashed
	// into the same manifest the runtime files land in.
	if (browserRuntime !== null) {
		for (const file of BROWSER_RUNTIME_FILES) {
			const relPath = `${BROWSER_RUNTIME_TARGET_DIR}/${file}`;
			await mkdir(dirname(join(output, relPath)), { recursive: true });
			await copyFile(join(browserRuntime.directory, file), join(output, relPath));
			skillFiles.push(await fileEntry(output, relPath, `${LATEST_ASSETS_DIR}.browserRuntime/${file}`));
		}
	}

	const layout = { binary: CLI_BINARY_NAME, launcher: LAUNCHER_NAME, lspDaemon: LSP_DAEMON_NAME, astGrepMcp: AST_GREP_MCP_NAME, gitBashMcp: GIT_BASH_MCP_NAME, desktopEngine: DESKTOP_ENGINE_NAME, skills: SKILLS_DIR, licenses: LICENSES_DIR, manifest: MANIFEST_NAME };
	const conditionalSkillPath = `${CONDITIONAL_SKILLS_DIR}/x-search/SKILL.md`;
	await mkdir(dirname(join(output, conditionalSkillPath)), { recursive: true });
	await copyFile(xSearchSkill, join(output, conditionalSkillPath));
	const conditionalSkills = {
		root: CONDITIONAL_SKILLS_DIR,
		names: ["x-search"],
		files: [await fileEntry(output, conditionalSkillPath, X_SEARCH_SKILL_SOURCE)],
	};

	const manifest = {
		schemaVersion: SCHEMA_VERSION,
		generator: "tools/package-native.mjs",
		layout,
		versions: {
			mhc: buildVersion,
			astGrepMcp: workspaceVersion,
			omoSenpi: omoSenpiVersion,
			sharedSkills: sharedSkillsVersion,
		},
		pins,
		sources: stagedSource,
		executables,
		licenses,
		schema,
		skills: { names: stagedNames, files: skillFiles },
		conditionalSkills,
	};
	await writeFile(join(output, MANIFEST_NAME), `${JSON.stringify(manifest, null, 2)}\n`, "utf8");

	const verification = await verify(output);
	if (!verification.ok) throw new Error(`staged manifest failed self-verification:\n  ${verification.errors.join("\n  ")}`);
	return { ok: true, output, manifestPath: join(output, MANIFEST_NAME), manifest };
}

// ---------- GLIBC ceiling ----------

const DEFAULT_GLIBC_CEILING = "2.28";

export function compareGlibcVersions(a, b) {
	const left = String(a).split(".").map(Number);
	const right = String(b).split(".").map(Number);
	for (let index = 0; index < Math.max(left.length, right.length); index++) {
		const delta = (left[index] ?? 0) - (right[index] ?? 0);
		if (delta !== 0) return delta < 0 ? -1 : 1;
	}
	return 0;
}

// Highest GLIBC_x.y symbol version an ELF64 little-endian image requires (via .gnu.version_r), or
// null when the image is not such an ELF or needs no versioned glibc symbol. Pure JS: no binutils.
export function highestGlibcRequirement(buffer) {
	if (buffer.length < 64 || buffer[0] !== 0x7f || buffer[1] !== 0x45 || buffer[2] !== 0x4c || buffer[3] !== 0x46) return null;
	if (buffer[4] !== 2 || buffer[5] !== 1) return null;
	const shoff = Number(buffer.readBigUInt64LE(0x28));
	const shentsize = buffer.readUInt16LE(0x3a);
	const shnum = buffer.readUInt16LE(0x3c);
	let highest = null;
	for (let index = 0; index < shnum; index++) {
		const header = shoff + index * shentsize;
		if (header + 64 > buffer.length) break;
		if (buffer.readUInt32LE(header + 4) !== 0x6ffffffe) continue;
		const offset = Number(buffer.readBigUInt64LE(header + 0x18));
		const link = buffer.readUInt32LE(header + 0x28);
		const info = buffer.readUInt32LE(header + 0x2c);
		const strtab = shoff + link * shentsize;
		const strOffset = Number(buffer.readBigUInt64LE(strtab + 0x18));
		const readString = (at) => {
			const start = strOffset + at;
			return buffer.toString("latin1", start, buffer.indexOf(0, start));
		};
		let verneed = offset;
		for (let entry = 0; entry < info; entry++) {
			const auxCount = buffer.readUInt16LE(verneed + 2);
			let aux = verneed + buffer.readUInt32LE(verneed + 8);
			for (let k = 0; k < auxCount; k++) {
				const match = /^GLIBC_(\d+(?:\.\d+)+)$/.exec(readString(buffer.readUInt32LE(aux + 8)));
				if (match && (highest === null || compareGlibcVersions(match[1], highest) > 0)) highest = match[1];
				aux += buffer.readUInt32LE(aux + 12);
			}
			verneed += buffer.readUInt32LE(verneed + 12);
		}
	}
	return highest;
}

async function glibcCeilingErrors(directory) {
	const ceiling = process.env.MHC_GLIBC_CEILING || DEFAULT_GLIBC_CEILING;
	if (!/^\d+(\.\d+)+$/.test(ceiling)) return [`MHC_GLIBC_CEILING must look like 2.28 (found ${JSON.stringify(ceiling)})`];
	const errors = [];
	const walk = async (dir) => {
		for (const entry of await readdir(dir, { withFileTypes: true })) {
			const absolute = join(dir, entry.name);
			if (entry.isDirectory()) await walk(absolute);
			else if (entry.isFile()) {
				const buffer = await readFile(absolute);
				const required = highestGlibcRequirement(buffer);
				if (required !== null && compareGlibcVersions(required, ceiling) > 0) {
					errors.push(`${absolute.slice(directory.length + 1)} requires GLIBC_${required}, above the GLIBC_${ceiling} ceiling`);
				}
			}
		}
	};
	await walk(directory);
	return errors;
}

// ---------- Windows C runtime ----------

// Runtime DLLs a clean Windows may lack; the static C runtime build imports none of them.
const DYNAMIC_CRT_DLL = /^(?:vcruntime140.*|msvcp140.*|concrt140|ucrtbase|api-ms-win-crt-.*)\.dll$/i;

// DLL names a PE32 or PE32+ image imports, normal and delay-loaded, or null when the image is not a
// PE. Throws when the import tables cannot be read. Pure JS: no dumpbin.
export function peImports(buffer) {
	if (buffer.length < 64 || buffer.toString("latin1", 0, 2) !== "MZ") return null;
	const pe = buffer.readUInt32LE(0x3c);
	if (buffer.toString("latin1", pe, pe + 4) !== "PE\0\0") return null;
	const sectionCount = buffer.readUInt16LE(pe + 6);
	const optional = pe + 24;
	const sections = optional + buffer.readUInt16LE(pe + 20);
	const magic = buffer.readUInt16LE(optional);
	if (magic !== 0x10b && magic !== 0x20b) throw new Error(`unknown optional header magic 0x${magic.toString(16)}`);
	const directories = optional + (magic === 0x20b ? 112 : 96);
	const directoryCount = buffer.readUInt32LE(directories - 4);
	const fileOffset = (rva) => {
		for (let index = 0; index < sectionCount; index++) {
			const section = sections + index * 40;
			const delta = rva - buffer.readUInt32LE(section + 12);
			if (delta >= 0 && delta < buffer.readUInt32LE(section + 16)) return buffer.readUInt32LE(section + 20) + delta;
		}
		throw new Error(`address 0x${rva.toString(16)} is outside every section`);
	};
	const names = [];
	// Both tables are arrays of fixed-size descriptors ended by one without a name.
	const readTable = (directory, descriptorSize, nameField) => {
		if (directory >= directoryCount) return;
		const table = buffer.readUInt32LE(directories + directory * 8);
		if (table === 0) return;
		for (let descriptor = fileOffset(table); ; descriptor += descriptorSize) {
			const name = buffer.readUInt32LE(descriptor + nameField);
			if (name === 0) return;
			const start = fileOffset(name);
			const end = buffer.indexOf(0, start);
			if (end === -1) throw new Error("unterminated DLL name");
			names.push(buffer.toString("latin1", start, end));
		}
	};
	readTable(1, 20, 12);
	readTable(13, 32, 4);
	return names;
}

/** Checks the executables we build; a third-party PE would not follow our link flags. */
async function dynamicCrtErrors(directory, executables) {
	const errors = [];
	for (const entry of executables) {
		// A malformed or missing entry is already reported by the manifest check.
		if (typeof entry?.path !== "string" || !existsSync(join(directory, entry.path))) continue;
		let imports;
		try {
			imports = peImports(await readFile(join(directory, entry.path)));
		} catch (error) {
			errors.push(`${entry.path} has unreadable PE imports: ${error.message}`);
			continue;
		}
		for (const dll of imports ?? []) {
			if (DYNAMIC_CRT_DLL.test(dll)) errors.push(`${entry.path} imports ${dll}; build with target-feature=+crt-static`);
		}
	}
	return errors;
}

// ---------- verification ----------

export async function verify(directory) {
	const manifestPath = join(directory, MANIFEST_NAME);
	if (!existsSync(manifestPath)) return { ok: false, errors: [`${MANIFEST_NAME} not found in ${directory}`] };
	let manifest;
	try {
		manifest = JSON.parse(await readFile(manifestPath, "utf8"));
	} catch (error) {
		return { ok: false, errors: [`${MANIFEST_NAME} is not valid JSON: ${error.message}`] };
	}
	const errors = [];
	if (manifest === null || typeof manifest !== "object" || Array.isArray(manifest)) {
		return { ok: false, errors: [`${MANIFEST_NAME} is not a manifest object`], manifest };
	}
	if (manifest.profile !== undefined) return { ok: false, errors: [`unknown manifest profile: ${JSON.stringify(manifest.profile)}`], manifest };
	// The manifest is the package proof, so verification requires its concrete identity: the exact
	// schema version and the exact layout the runtime resolves. An empty or foreign object must not
	// pass just because its optional arrays are absent.
	if (manifest.schemaVersion !== SCHEMA_VERSION) errors.push(`unsupported schemaVersion: ${JSON.stringify(manifest.schemaVersion)} (expected ${SCHEMA_VERSION})`);
	const expectedLayout = { binary: CLI_BINARY_NAME, launcher: LAUNCHER_NAME, lspDaemon: LSP_DAEMON_NAME, astGrepMcp: AST_GREP_MCP_NAME, gitBashMcp: GIT_BASH_MCP_NAME, desktopEngine: DESKTOP_ENGINE_NAME, skills: SKILLS_DIR, licenses: LICENSES_DIR, manifest: MANIFEST_NAME };
	for (const [key, value] of Object.entries(expectedLayout)) {
		if (manifest.layout?.[key] !== value) errors.push(`layout.${key} must be ${JSON.stringify(value)} (found ${JSON.stringify(manifest.layout?.[key])})`);
	}
	// Provenance: the manifest must record the senpi pin as a full commit and the staging source it
	// actually used must prove its identity (the repository-owned overlay's declared latest commit and
	// names). This is read from the manifest alone, so a staged directory verifies without resolving
	// any host path.
	for (const error of provenanceErrors(manifest.pins, manifest.sources)) errors.push(error);
	const check = async (entry) => {
		if (entry === null || typeof entry !== "object" || typeof entry.path !== "string") {
			errors.push("manifest entry without a path");
			return;
		}
		const absolute = join(directory, entry.path);
		if (!existsSync(absolute)) {
			errors.push(`missing: ${entry.path}`);
			return;
		}
		const info = await stat(absolute);
		if (!info.isFile()) {
			errors.push(`not a regular file: ${entry.path}`);
			return;
		}
		if (info.size !== entry.size) errors.push(`size mismatch: ${entry.path} (${info.size} != ${entry.size})`);
		if ((await sha256(absolute)) !== entry.sha256) errors.push(`sha256 mismatch: ${entry.path}`);
		if (modeString(info.mode) !== entry.mode) errors.push(`mode mismatch: ${entry.path} (${modeString(info.mode)} != ${entry.mode})`);
	};
	const executables = Array.isArray(manifest.executables) ? manifest.executables : [];
	const licenses = Array.isArray(manifest.licenses) ? manifest.licenses : [];
	const schemaEntries = manifest.schema !== null && typeof manifest.schema === "object" && !Array.isArray(manifest.schema) ? [manifest.schema] : [];
	const skillFiles = Array.isArray(manifest.skills?.files) ? manifest.skills.files : [];
	const conditionalSkillFiles = Array.isArray(manifest.conditionalSkills?.files) ? manifest.conditionalSkills.files : [];
	for (const entry of executables) await check(entry);
	for (const entry of licenses) await check(entry);
	for (const entry of schemaEntries) await check(entry);
	for (const entry of skillFiles) await check(entry);
	for (const entry of conditionalSkillFiles) await check(entry);
	const conditionalSkillPath = `${CONDITIONAL_SKILLS_DIR}/x-search/SKILL.md`;
	if (manifest.conditionalSkills?.root !== CONDITIONAL_SKILLS_DIR ||
		!manifest.conditionalSkills?.names?.includes("x-search") ||
		!conditionalSkillFiles.some((entry) => entry?.path === conditionalSkillPath)) {
		errors.push("required conditional x-search skill missing from the manifest");
	}
	// versions.mhc is the install directory name (versions/<version>/): it must be the concrete build version.
	if (typeof manifest.versions?.mhc !== "string" || !BUILD_VERSION_PATTERN.test(manifest.versions.mhc)) {
		errors.push(`versions.mhc must be the payload build version (found ${JSON.stringify(manifest.versions?.mhc)})`);
	}
	// Required entries: every executable the runtime resolves as a binary sibling, every legacy
	// updater compatibility alias, and every retained license text must be present, so a manifest
	// cannot omit a shipped asset.
	for (const required of [
		CLI_BINARY_NAME,
		LAUNCHER_NAME,
		LSP_DAEMON_NAME,
		AST_GREP_MCP_NAME,
		GIT_BASH_MCP_NAME,
		DESKTOP_ENGINE_NAME,
		...LEGACY_SIBLING_ALIASES.map((alias) => alias.legacy),
	]) {
		if (!executables.some((entry) => entry?.path === required)) errors.push(`required executable missing from the manifest: ${required}`);
	}
	// The published config schema is a required shipped asset: the manifest must carry it, it must be
	// hashed, and the staged file must be present.
	if (manifest.schema === undefined) {
		errors.push(`required published schema missing from the manifest: ${SCHEMA_ASSET_NAME}`);
	} else {
		if (manifest.schema.path !== SCHEMA_ASSET_NAME) errors.push(`schema.path must be ${JSON.stringify(SCHEMA_ASSET_NAME)} (found ${JSON.stringify(manifest.schema.path)})`);
		if (!existsSync(join(directory, SCHEMA_ASSET_NAME))) errors.push(`missing published schema: ${SCHEMA_ASSET_NAME}`);
	}
	// The browser engine runtime is required exactly when the manifest declares it: a declared
	// runtime whose files are not hashed would ship a `browser` skill whose loader throws.
	const declaredRuntime = manifest.sources?.latestAssets?.browserRuntime;
	if (declaredRuntime !== undefined) {
		if (declaredRuntime === null || typeof declaredRuntime !== "object" || Array.isArray(declaredRuntime)) {
			errors.push("sources.latestAssets.browserRuntime must record the staged browser engine runtime");
		} else {
			if (declaredRuntime.skill !== BROWSER_SKILL_NAME) errors.push(`browserRuntime.skill must be ${JSON.stringify(BROWSER_SKILL_NAME)} (found ${JSON.stringify(declaredRuntime.skill)})`);
			if (declaredRuntime.targetDir !== BROWSER_RUNTIME_TARGET_DIR) errors.push(`browserRuntime.targetDir must be ${JSON.stringify(BROWSER_RUNTIME_TARGET_DIR)} (found ${JSON.stringify(declaredRuntime.targetDir)})`);
			if (typeof declaredRuntime.dependency?.commit !== "string" || !COMMIT_PATTERN.test(declaredRuntime.dependency.commit)) errors.push("browserRuntime.dependency.commit must be a full 40-hex commit");
			if (typeof declaredRuntime.version !== "string" || declaredRuntime.version.length === 0) errors.push("browserRuntime.version must record the materialized omowright version");
			if (typeof declaredRuntime.sourceDigest !== "string" || !/^[0-9a-f]{64}$/.test(declaredRuntime.sourceDigest)) errors.push("browserRuntime.sourceDigest must be a 64-hex digest");
			const runtimeFiles = Array.isArray(declaredRuntime.files) ? declaredRuntime.files : [];
			if (runtimeFiles.length === 0) errors.push("browserRuntime.files must list the staged runtime files");
			for (const relPath of runtimeFiles) {
				if (!skillFiles.some((entry) => entry?.path === relPath)) errors.push(`declared browser runtime file is not in the hashed manifest: ${relPath}`);
				if (typeof relPath === "string" && !existsSync(join(directory, relPath))) errors.push(`missing browser runtime file: ${relPath}`);
			}
		}
	}
	for (const license of LICENSE_FILES) {
		const relPath = `${LICENSES_DIR}/${license.name}`;
		if (!licenses.some((entry) => entry?.path === relPath)) errors.push(`required license missing from the manifest: ${relPath}`);
	}
	const skillNames = Array.isArray(manifest.skills?.names) ? manifest.skills.names : [];
	if (skillNames.length === 0) errors.push("manifest declares no builtin skills");
	if (skillFiles.length === 0) errors.push("manifest declares no staged skill files");
	const skillsDir = manifest.layout?.skills ?? SKILLS_DIR;
	for (const name of skillNames) {
		const skillMd = `${skillsDir}/${name}/SKILL.md`;
		if (!skillFiles.some((entry) => entry?.path === skillMd)) errors.push(`declared skill SKILL.md is not in the hashed manifest: ${skillMd}`);
		if (!existsSync(join(directory, skillsDir, name, "SKILL.md"))) errors.push(`missing skill: ${name}`);
	}
	for (const error of await glibcCeilingErrors(directory)) errors.push(error);
	for (const error of await dynamicCrtErrors(directory, executables)) errors.push(error);
	return { ok: errors.length === 0, errors, manifest };
}

function manifestFileCount(manifest) {
	return (manifest?.executables?.length ?? 0) + (manifest?.licenses?.length ?? 0) + (manifest?.schema ? 1 : 0) + (manifest?.skills?.files?.length ?? 0) + (manifest?.conditionalSkills?.files?.length ?? 0);
}

/**
 * Recomputes sha256, size and mode for every declared entry in `manifest.executables` after
 * in-place signing (for example macOS Developer ID `codesign`), keeping every other manifest field
 * and recorded file entry untouched, then runs full `verify()` so unrelated tampering still fails.
 */
export async function refreshExecutables(directory) {
	const root = resolve(directory);
	const manifestPath = join(root, MANIFEST_NAME);
	if (!existsSync(manifestPath)) throw new Error(`${MANIFEST_NAME} not found in ${root}`);
	let manifest;
	try {
		manifest = JSON.parse(await readFile(manifestPath, "utf8"));
	} catch (error) {
		throw new Error(`${MANIFEST_NAME} is not valid JSON: ${error.message}`);
	}
	if (manifest === null || typeof manifest !== "object" || Array.isArray(manifest) || !Array.isArray(manifest.executables) || manifest.executables.length === 0) {
		throw new Error(`${MANIFEST_NAME} declares no executables in ${root}`);
	}
	const updated = [];
	for (const entry of manifest.executables) {
		if (entry === null || typeof entry !== "object" || typeof entry.path !== "string" || entry.path.length === 0) {
			throw new Error(`${MANIFEST_NAME} contains an executable entry without a path`);
		}
		const absolute = join(root, entry.path);
		if (!existsSync(absolute) || !(await stat(absolute)).isFile()) {
			throw new Error(`declared executable is missing or not a regular file: ${entry.path}`);
		}
		updated.push(await fileEntry(root, entry.path, entry.source));
	}
	const nextManifest = { ...manifest, executables: updated };
	await writeFile(manifestPath, `${JSON.stringify(nextManifest, null, 2)}\n`, "utf8");
	const verification = await verify(root);
	if (!verification.ok) {
		await writeFile(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`, "utf8");
		throw new Error(`refreshed manifest failed verification:\n  ${verification.errors.join("\n  ")}`);
	}
	return { ok: true, output: root, manifestPath, manifest: nextManifest };
}

// ---------- self-test ----------

async function selfTest() {
	const root = await mkdtemp(join(tmpdir(), "package-native-self-"));
	const results = [];
	const check = (name, condition) => {
		results.push({ name, ok: Boolean(condition) });
		console.log(`${condition ? "ok  " : "FAIL"} ${name}`);
	};
	const expectReject = async (name, promise, includes) => {
		try {
			await promise;
			check(name, false);
		} catch (error) {
			check(name, typeof includes === "string" ? String(error.message).includes(includes) : true);
		}
	};
	try {
		check("glibc version comparison is numeric, not lexical", compareGlibcVersions("2.9", "2.28") < 0 && compareGlibcVersions("2.43", "2.28") > 0 && compareGlibcVersions("2.28", "2.28.0") === 0);
		const realRepo = resolve(dirname(fileURLToPath(import.meta.url)), "..");
		const missingSources = LICENSE_FILES.filter((license) => license.source !== "THIRD_PARTY_LICENSES.md" && !existsSync(join(realRepo, license.source))).map((license) => license.source);
		check(`every non-generated LICENSE_FILES source exists in the real repo${missingSources.length ? ` (missing: ${missingSources.join(", ")})` : ""}`, missingSources.length === 0);
		{
			// Synthetic ELF64 little-endian aarch64 (e_machine 0xb7) image with a .gnu.version_r needing GLIBC_2.17 and GLIBC_2.34.
			const strtab = Buffer.from("\0libc.so.6\0GLIBC_2.17\0GLIBC_2.34\0", "latin1");
			const verneed = Buffer.alloc(48);
			verneed.writeUInt16LE(1, 0);
			verneed.writeUInt16LE(2, 2);
			verneed.writeUInt32LE(1, 4);
			verneed.writeUInt32LE(16, 8);
			verneed.writeUInt32LE(0, 12);
			verneed.writeUInt32LE(11, 16 + 8);
			verneed.writeUInt32LE(16, 16 + 12);
			verneed.writeUInt32LE(22, 32 + 8);
			const strOffset = 64;
			const verneedOffset = strOffset + strtab.length;
			const shoff = verneedOffset + verneed.length;
			const image = Buffer.alloc(shoff + 3 * 64);
			image.set([0x7f, 0x45, 0x4c, 0x46, 2, 1, 1], 0);
			image.writeUInt16LE(0xb7, 0x12);
			image.writeBigUInt64LE(BigInt(shoff), 0x28);
			image.writeUInt16LE(64, 0x3a);
			image.writeUInt16LE(3, 0x3c);
			strtab.copy(image, strOffset);
			verneed.copy(image, verneedOffset);
			const verneedHeader = shoff + 64;
			image.writeUInt32LE(0x6ffffffe, verneedHeader + 4);
			image.writeBigUInt64LE(BigInt(verneedOffset), verneedHeader + 0x18);
			image.writeUInt32LE(2, verneedHeader + 0x28);
			image.writeUInt32LE(1, verneedHeader + 0x2c);
			image.writeBigUInt64LE(BigInt(strOffset), shoff + 2 * 64 + 0x18);
			check("glibc checker reads the highest requirement from an aarch64 ELF64 fixture", highestGlibcRequirement(image) === "2.34");
		}
		// Synthetic PE image with one section holding the normal and delay import tables.
		const peFixture = ({ imports = [], delayImports = [], pe32Plus = true }) => {
			const image = Buffer.alloc(0x600);
			const directories = 0x58 + (pe32Plus ? 112 : 96);
			const sections = directories + 16 * 8;
			image.write("MZ", 0, "latin1");
			image.writeUInt32LE(0x40, 0x3c);
			image.write("PE\0\0", 0x40, "latin1");
			image.writeUInt16LE(1, 0x46);
			image.writeUInt16LE(sections - 0x58, 0x54);
			image.writeUInt16LE(pe32Plus ? 0x20b : 0x10b, 0x58);
			image.writeUInt32LE(16, directories - 4);
			image.writeUInt32LE(0x1000, sections + 12);
			image.writeUInt32LE(0x400, sections + 16);
			image.writeUInt32LE(0x200, sections + 20);
			let nameOffset = 0x400;
			const table = (names, directory, offset, descriptorSize, nameField) => {
				if (names.length === 0) return;
				image.writeUInt32LE(offset + 0xe00, directories + directory * 8);
				names.forEach((name, index) => {
					image.writeUInt32LE(nameOffset + 0xe00, offset + index * descriptorSize + nameField);
					nameOffset += image.write(`${name}\0`, nameOffset, "latin1");
				});
			};
			table(imports, 1, 0x200, 20, 12);
			table(delayImports, 13, 0x300, 32, 4);
			return image;
		};
		for (const pe32Plus of [true, false]) {
			const names = peImports(peFixture({ imports: ["KERNEL32.dll", "ntdll.dll"], delayImports: ["user32.dll"], pe32Plus }));
			check(`PE reader lists normal and delay imports (${pe32Plus ? "PE32+" : "PE32"})`, JSON.stringify(names) === JSON.stringify(["KERNEL32.dll", "ntdll.dll", "user32.dll"]));
		}
		check("PE reader ignores a file that is not a PE", peImports(Buffer.from("#!/bin/sh\necho not a PE\n".repeat(8))) === null);

		const repo = join(root, "repo");
		const binDir = join(root, "bin");
		const overlayDir = join(repo, LATEST_ASSETS_DIR);
		const overlaySkills = join(overlayDir, "skills");
		const names = ["alpha", "beta", "browser", "gamma"];
		const overlayCommit = "c".repeat(40);
		const schemaFixture = `${JSON.stringify({ $schema: "http://json-schema.org/draft-07/schema#", $id: "https://raw.githubusercontent.com/code-yeongyu/oh-my-openagent/dev/assets/omo.schema.json", title: "OmO Configuration", type: "object", properties: { a: { type: "string" } }, required: ["a"], additionalProperties: false }, null, 2)}`;

		await mkdir(dirname(join(repo, X_SEARCH_SKILL_SOURCE)), { recursive: true });
		await writeFile(join(repo, X_SEARCH_SKILL_SOURCE), "---\nname: x-search\n---\nconditional fixture\n");
		await mkdir(join(repo, "LICENSES"), { recursive: true });
		await writeFile(join(repo, "Cargo.toml"), `[workspace]\n\n[workspace.package]\nversion = "9.9.9"\n`);
		for (const license of LICENSE_FILES) {
			await mkdir(dirname(join(repo, license.source)), { recursive: true });
			await writeFile(join(repo, license.source), `fixture for ${license.name}\n`);
		}
		await mkdir(join(repo, "assets"), { recursive: true });
		await writeFile(join(repo, SCHEMA_ASSET_SOURCE), schemaFixture);

		// A skill fixture: a SKILL.md, a reference, and debris the staging filter must drop.
		const putSkill = async (name, marker) => {
			const base = join(overlaySkills, name);
			await mkdir(join(base, "references"), { recursive: true });
			await writeFile(join(base, "SKILL.md"), `# ${name}\n${marker}\n`);
			await writeFile(join(base, "references/note.md"), `note ${marker}\n`);
			await writeFile(join(base, ".gitignore"), "ignored\n");
			await writeFile(join(base, "junk.test.ts"), "ignored\n");
			// Nested test directories are source-only; a skill's top-level tests/ still ships.
			for (const dir of ["engine/tests", "scripts/__tests__", "lib/unit_test", "tests"]) {
				await mkdir(join(base, dir), { recursive: true });
				await writeFile(join(base, dir, "case.txt"), "test\n");
			}
		};
		for (const name of names) await putSkill(name, "overlay");

		// The overlay's declared file set is exactly what listFiles() ships, each bound by sha256.
		const declaredFor = async (name) => {
			const base = join(overlaySkills, name);
			const files = [];
			for (const rel of await listFiles(base, { skillTree: true })) {
				files.push({ path: rel, bytes: (await stat(join(base, rel))).size, sha256: await sha256(join(base, rel)) });
			}
			return files;
		};
		const writeOverlay = async (overrides = {}) => {
			const skills = {};
			for (const name of names) skills[name] = await declaredFor(name);
			const overlay = {
				schemaVersion: 1,
				name: "fixture-overlay",
				commit: overlayCommit,
				selection: [...names],
				retired: [],
				skills,
				versions: { omoSenpi: "5.0.0-beta.9", sharedSkills: "0.1.0" },
				...overrides,
			};
			await mkdir(overlayDir, { recursive: true });
			await writeFile(join(overlayDir, LATEST_MANIFEST_NAME), `${JSON.stringify(overlay, null, 2)}\n`);
		};
		await writeOverlay();
		const pinsFixture = (senpi) => `# Source pins\n\n| Source | Short | Full commit | Location |\n| --- | --- | --- | --- |\n| senpi | aaaaaaa | ${senpi} | fixture |\n`;
		await writeFile(join(repo, "PINS.md"), pinsFixture("a".repeat(40)));

		await mkdir(binDir, { recursive: true });
		await writeFile(join(binDir, "mhc"), "#!/bin/sh\necho v2026.1.2-fixture\n");
		await writeFile(join(binDir, LAUNCHER_NAME), "#!/bin/sh\necho launcher\n");
		await chmod(join(binDir, "mhc"), 0o755);
		await writeFile(join(binDir, AST_GREP_MCP_NAME), "#!/bin/sh\necho ast-grep\n");
		await writeFile(join(binDir, GIT_BASH_MCP_NAME), "#!/bin/sh\necho git-bash\n");
		await writeFile(join(binDir, LSP_DAEMON_NAME), "#!/bin/sh\necho lsp\n");
		await writeFile(join(binDir, DESKTOP_ENGINE_NAME), "#!/bin/sh\necho desktop\n");

		const stageArgs = (output, extra = {}) => ({ binary: join(binDir, "mhc"), output, repoRoot: repo, ...extra });
		const out = join(root, "out");
		const result = await stage(stageArgs(out));
		check("stage writes a schema-versioned manifest", result.ok && result.manifest.schemaVersion === 1);
		check("mhc staged beside a skills directory", existsSync(join(out, "mhc")) && existsSync(join(out, "skills/alpha/SKILL.md")));
		check("the LSP daemon is staged as a required sibling", existsSync(join(out, LSP_DAEMON_NAME)));
		check("the ast-grep server is staged as a required sibling", existsSync(join(out, AST_GREP_MCP_NAME)));
		check("the git-bash server is staged as a required sibling", existsSync(join(out, GIT_BASH_MCP_NAME)));
		check("the desktop engine is staged as a required sibling", existsSync(join(out, DESKTOP_ENGINE_NAME)));
		check(
			"legacy sibling compatibility aliases are staged and match their MIT replacements",
			LEGACY_SIBLING_ALIASES.every(({ legacy, replacement }) => {
				const legacyEntry = result.manifest.executables.find((entry) => entry.path === legacy);
				const replacementEntry = result.manifest.executables.find((entry) => entry.path === replacement);
				return existsSync(join(out, legacy)) && legacyEntry !== undefined && replacementEntry !== undefined && legacyEntry.sha256 === replacementEntry.sha256;
			}),
		);
		check("staged skills are the sorted overlay selection", JSON.stringify(result.manifest.skills.names) === JSON.stringify(names));
		check("skill debris excluded", !existsSync(join(out, "skills/alpha/.gitignore")) && !existsSync(join(out, "skills/alpha/junk.test.ts")));
		check("nested skill test dirs excluded at any depth", ["engine/tests", "scripts/__tests__", "lib/unit_test"].every((dir) => !existsSync(join(out, "skills/alpha", dir))));
		check("a skill's top-level tests/ still ships", existsSync(join(out, "skills/alpha/tests/case.txt")));
		check("licenses retained", LICENSE_FILES.every((license) => existsSync(join(out, LICENSES_DIR, license.name))));
		check("the staged licence set is exactly the retained MIT set", JSON.stringify((await listFiles(join(out, LICENSES_DIR))).sort()) === JSON.stringify(LICENSE_FILES.map((license) => license.name).sort()));
		check("versions recorded from the overlay", result.manifest.versions.omoSenpi === "5.0.0-beta.9");
		check("versions.mhc is the payload build version, not Cargo.toml", result.manifest.versions.mhc === "2026.1.2-fixture" && result.manifest.versions.mhc !== "9.9.9");
		check("launcher staged as a tracked executable beside the payload", existsSync(join(out, LAUNCHER_NAME)) && result.manifest.layout.launcher === LAUNCHER_NAME && result.manifest.executables.some((entry) => entry.path === LAUNCHER_NAME) && ((await stat(join(out, LAUNCHER_NAME))).mode & 0o111) !== 0);
		check("the staged source records the overlay identity", result.manifest.sources.latestAssets.commit === overlayCommit && result.manifest.sources.latestAssets.root === overlayDir && result.manifest.sources.latestAssets.pinCommit === undefined);
		check("the staged source never records a pinned checkout", result.manifest.sources.latestAssets.omoRoot === undefined && result.manifest.sources.latestAssets.omoCommit === undefined);

		const verifyResult = await verify(out);
		check("a freshly staged package verifies", verifyResult.ok);
		const overrideOut = join(root, "build-version-override");
		const overridden = await stage(stageArgs(overrideOut, { buildVersion: "v7.7.7" }));
		check("--build-version overrides the payload probe and drops a leading v", overridden.manifest.versions.mhc === "7.7.7");
		await expectReject("an unusable build version is refused", stage(stageArgs(join(root, "bad-build-version"), { buildVersion: "../evil" })), "build version");

		const spaced = join(root, "out with spaces");
		check("staging directory may contain spaces", (await stage(stageArgs(spaced))).ok && (await verify(spaced)).ok);
		await expectReject("non-empty staging directory is refused", stage(stageArgs(out)), "not empty");
		check("--force restages a non-empty directory", (await stage(stageArgs(out, { force: true }))).ok && (await verify(out)).ok);
		await expectReject("staging into the filesystem root is refused", stage(stageArgs("/")), "refusing to stage");
		await expectReject("staging into the home directory is refused", stage(stageArgs(homedir())), "refusing to stage");
		await expectReject("missing binary is refused", stage({ binary: join(binDir, "nope"), output: join(root, "no-binary"), repoRoot: repo }), "not a regular file");
		await expectReject("missing launcher is diagnosed", stage({ binary: join(binDir, "mhc"), launcherBinary: join(binDir, "nope"), output: join(root, "missing-launcher"), repoRoot: repo }), "launcher");
		await expectReject("missing LSP daemon sibling is diagnosed", stage(stageArgs(join(root, "missing-lsp"), { lspDaemonBinary: join(binDir, "nope") })), "native LSP daemon not found");
		await expectReject("missing ast-grep sibling is diagnosed", stage(stageArgs(join(root, "missing-ast-grep"), { astGrepBinary: join(binDir, "nope") })), "native ast-grep server not found");
		await expectReject("missing git-bash sibling is diagnosed", stage(stageArgs(join(root, "missing-git-bash"), { gitBashBinary: join(binDir, "nope") })), "git-bash MCP server not found");
		await expectReject("missing desktop engine sibling is diagnosed", stage(stageArgs(join(root, "missing-desktop"), { desktopEngineBinary: join(binDir, "nope") })), "desktop engine not found");

		// Windows C runtime: a dynamically linked executable needs DLLs a clean Windows lacks.
		const peEngine = join(root, "pe-engine.exe");
		const stagePe = async (name, image) => {
			await writeFile(peEngine, image);
			return stage(stageArgs(join(root, name), { desktopEngineBinary: peEngine }));
		};
		check("a PE with a static C runtime is packaged", (await stagePe("pe-static", peFixture({ imports: ["KERNEL32.dll", "api-ms-win-core-synch-l1-2-0.dll"], delayImports: ["user32.dll"] }))).ok);
		for (const dll of ["VCRUNTIME140.dll", "vcruntime140_1.dll", "MSVCP140.dll", "concrt140.dll", "ucrtbase.dll", "api-ms-win-crt-runtime-l1-1-0.dll"]) {
			await expectReject(`a PE importing ${dll} is refused`, stagePe(`pe-${dll}`, peFixture({ imports: ["KERNEL32.dll", dll] })), `${DESKTOP_ENGINE_NAME} imports ${dll}; build with target-feature=+crt-static`);
		}
		await expectReject("a PE delay-importing VCRUNTIME140.dll is refused", stagePe("pe-delay", peFixture({ delayImports: ["VCRUNTIME140.dll"] })), "imports VCRUNTIME140.dll");
		await expectReject("a PE with unreadable imports is refused", stagePe("pe-truncated", peFixture({ imports: ["KERNEL32.dll"] }).subarray(0, 0x200)), "unreadable PE imports");

		// Overlay refusals: every one must happen before the destination is cleared.
		await writeOverlay({ commit: "not-a-commit" });
		await expectReject("an overlay commit that is not a full sha is refused", stage(stageArgs(join(root, "bad-commit"))), "commit must be a full 40-hex commit");
		await writeOverlay({ selection: [] });
		await expectReject("an overlay with no selection is refused", stage(stageArgs(join(root, "no-selection"))), "declares no selection");
		await writeOverlay({ retired: ["gamma"] });
		await expectReject("overlapping selection and retired lists are refused", stage(stageArgs(join(root, "overlap"))), "overlap");
		await writeOverlay({ selection: [...names, "missing-skill"] });
		await expectReject("a selected skill with no declared files is refused", stage(stageArgs(join(root, "missing-skill"))), "missing-skill");
		await writeOverlay();
		await writeFile(join(overlaySkills, "alpha", "extra.md"), "undeclared\n");
		await expectReject("an undeclared file in a skill tree is refused", stage(stageArgs(join(root, "extra-file"))), "file set differs from its declaration");
		await rm(join(overlaySkills, "alpha", "extra.md"));
		await writeFile(join(overlaySkills, "beta", "references/note.md"), "tampered\n");
		await expectReject("a file whose bytes disagree with its sha256 is refused", stage(stageArgs(join(root, "tampered"))), "disagree with their recorded bytes or sha256");
		await writeFile(join(overlaySkills, "beta", "references/note.md"), "note overlay\n");
		const wrongSize = (await declaredFor("beta")).map((entry) => ({ ...entry, bytes: entry.path === "references/note.md" ? entry.bytes + 1 : entry.bytes }));
		await writeOverlay({ skills: { ...Object.fromEntries(await Promise.all(names.map(async (name) => [name, await declaredFor(name)]))), beta: wrongSize } });
		await expectReject("a file whose size disagrees with its declared bytes is refused", stage(stageArgs(join(root, "wrong-size"))), "recorded bytes or sha256: references/note.md");
		await writeOverlay();
		// The destination is cleared only after every input validates, so a refused run leaves an
		// existing stage intact even under --force.
		await writeOverlay({ pinCommit: "a".repeat(40) });
		await expectReject("a rejected overlay preserves the existing stage", stage(stageArgs(out, { force: true })), "disagrees with the overlay commit");
		check("the preserved stage still verifies", existsSync(join(out, "skills/alpha/SKILL.md")) && (await verify(out)).ok);
		await writeOverlay();

		// Schema and conditional skill are required shipped assets resolved before the destination is cleared.
		await rm(join(repo, SCHEMA_ASSET_SOURCE));
		await expectReject("a missing published schema is refused", stage(stageArgs(join(root, "no-schema"))), "published config schema not found");
		await writeFile(join(repo, SCHEMA_ASSET_SOURCE), schemaFixture);
		const xSearchBackup = await readFile(join(repo, X_SEARCH_SKILL_SOURCE), "utf8");
		await rm(join(repo, X_SEARCH_SKILL_SOURCE));
		await expectReject("a missing conditional x-search skill is refused", stage(stageArgs(join(root, "no-x-search"))), "conditional x-search skill not found");
		await writeFile(join(repo, X_SEARCH_SKILL_SOURCE), xSearchBackup);

		// Provenance: the senpi pin is required and must be a concrete commit; the overlay records the
		// pin it was synced against, which may legitimately equal its own commit.
		await writeFile(join(repo, "PINS.md"), "# Source pins\n\n| Source | Short | Full commit | Location |\n| --- | --- | --- | --- |\n");
		await expectReject("a missing senpi pin is refused", stage(stageArgs(join(root, "no-pin"))), "pin senpi must be a full 40-hex commit");
		await writeFile(join(repo, "PINS.md"), pinsFixture("a".repeat(40)));
		// An overlay synced exactly at the pin is legitimate and its identity is recorded.
		await writeOverlay({ pinCommit: "a".repeat(40), commit: "a".repeat(40) });
		const atPin = await stage(stageArgs(join(root, "pin-equal")));
		check("an overlay synced exactly at the senpi pin is accepted and records it", atPin.ok && atPin.manifest.sources.latestAssets.pinCommit === "a".repeat(40));
		await writeOverlay();

		// Verification negatives, from a tampered copy of a good stage.
		const tampered = join(root, "tampered-stage");
		await copyTree(out, tampered);
		await writeFile(join(tampered, "licenses/MIT.txt"), "tampered\n");
		const badHash = await verify(tampered);
		check("verify rejects a file whose bytes no longer match the manifest", !badHash.ok && badHash.errors.some((error) => error.includes("sha256")));

		const resigned = join(root, "resigned-stage");
		await copyTree(out, resigned);
		const resignedBin = join(resigned, CLI_BINARY_NAME);
		const prevHash = result.manifest.executables.find((entry) => entry.path === CLI_BINARY_NAME).sha256;
		await writeFile(resignedBin, "#!/bin/sh\necho v2026.1.2-fixture\n# signed-bytes\n");
		await chmod(resignedBin, 0o755);
		const refreshed = await refreshExecutables(resigned);
		const nextHash = refreshed.manifest.executables.find((entry) => entry.path === CLI_BINARY_NAME).sha256;
		check("refreshExecutables updates modified executable hashes and passes verify", refreshed.ok && nextHash !== prevHash && (await verify(resigned)).ok);
		await writeFile(join(resigned, "licenses/MIT.txt"), "tampered\n");
		await expectReject("refreshExecutables refuses a stage with a tampered non-executable file", refreshExecutables(resigned), "sha256");

		const extra = join(root, "extra-stage");
		await copyTree(out, extra);
		await writeFile(join(extra, "skills/alpha/undeclared.md"), "x\n");
		const extraResult = await verify(extra);
		// verify proves every declared file; it does not police the rest of the tree, because the
		// staged content is bound at stage() time by the overlay's per-skill declaration.
		check("verify proves the declared files and ignores an undeclared extra file", extraResult.ok);

		const missingSibling = join(root, "missing-stage");
		await copyTree(out, missingSibling);
		await rm(join(missingSibling, GIT_BASH_MCP_NAME));
		const missingResult = await verify(missingSibling);
		check("verify rejects a missing required sibling", !missingResult.ok && missingResult.errors.some((error) => error.includes(GIT_BASH_MCP_NAME)));

		const missingLegacyAlias = join(root, "missing-legacy-alias");
		await copyTree(out, missingLegacyAlias);
		const legacyAliasName = LEGACY_SIBLING_ALIASES[0].legacy;
		await rm(join(missingLegacyAlias, legacyAliasName));
		const missingLegacyManifest = JSON.parse(await readFile(join(missingLegacyAlias, MANIFEST_NAME), "utf8"));
		missingLegacyManifest.executables = missingLegacyManifest.executables.filter((entry) => entry.path !== legacyAliasName);
		await writeFile(join(missingLegacyAlias, MANIFEST_NAME), `${JSON.stringify(missingLegacyManifest, null, 2)}\n`);
		const missingLegacyResult = await verify(missingLegacyAlias);
		check("verify rejects a manifest omitting a legacy updater compatibility alias", !missingLegacyResult.ok && missingLegacyResult.errors.some((error) => error.includes("required executable missing") && error.includes(legacyAliasName)));

		const ghostStage = join(root, "ghost-stage");
		await copyTree(out, ghostStage);
		const ghostManifest = JSON.parse(await readFile(join(ghostStage, MANIFEST_NAME), "utf8"));
		ghostManifest.licenses.push({ path: "licenses/EXTRA.txt", source: "LICENSES/EXTRA.txt", sha256: "0".repeat(64), size: 1, mode: "644" });
		await writeFile(join(ghostStage, MANIFEST_NAME), `${JSON.stringify(ghostManifest, null, 2)}\n`);
		const ghostResult = await verify(ghostStage);
		check("verify rejects a manifest declaring a staged file that does not exist", !ghostResult.ok && ghostResult.errors.some((error) => error.includes("EXTRA.txt")));

		// Browser runtime: required when the overlay declares it, and identity-bound.
		const runtimeOverlayRoot = join(root, "runtime-overlay");
		await copyTree(overlayDir, runtimeOverlayRoot);
		const runtimeDir = join(root, "runtime-dir");
		await mkdir(runtimeDir, { recursive: true });
		const writeRuntime = async (overrides = {}) => {
			const runtimeManifest = { name: "omowright", version: "1.2.3", commit: "e".repeat(40), sourceDigest: "f".repeat(64), ...overrides };
			await writeFile(join(runtimeDir, BROWSER_RUNTIME_MANIFEST), JSON.stringify(runtimeManifest, null, 2));
			for (const file of BROWSER_RUNTIME_FILES) {
				if (file === BROWSER_RUNTIME_MANIFEST) continue;
				await writeFile(join(runtimeDir, file), `fixture ${file}\n`);
			}
		};
		await writeRuntime();
		const runtimeOverlayManifest = JSON.parse(await readFile(join(runtimeOverlayRoot, LATEST_MANIFEST_NAME), "utf8"));
		runtimeOverlayManifest.browserRuntime = {
			skill: BROWSER_SKILL_NAME,
			targetDir: BROWSER_RUNTIME_TARGET_DIR,
			materializer: "assets/omo-latest/stage-owright-runtime.mjs",
			dependency: { name: "omowright", spec: "1.2.3", commit: "e".repeat(40), version: "1.2.3" },
		};
		await writeFile(join(runtimeOverlayRoot, LATEST_MANIFEST_NAME), `${JSON.stringify(runtimeOverlayManifest, null, 2)}\n`);
		const runtimeOut = join(root, "runtime-out");
		const runtimeResult = await stage(stageArgs(runtimeOut, { latestAssets: runtimeOverlayRoot, omowrightRuntime: runtimeDir }));
		const runtimeRecorded = runtimeResult.manifest.sources.latestAssets.browserRuntime;
		check("a declared browser runtime is staged and identified", existsSync(join(runtimeOut, BROWSER_RUNTIME_TARGET_DIR, "index.js")) && runtimeRecorded?.dependency.commit === "e".repeat(40) && runtimeRecorded?.version === "1.2.3");
		check("a stage with a browser runtime verifies", (await verify(runtimeOut)).ok);
		await expectReject("a declared runtime with no --omowright-runtime is refused", stage(stageArgs(join(root, "runtime-missing"), { latestAssets: runtimeOverlayRoot })), "--omowright-runtime");
		await writeRuntime({ commit: "f".repeat(40) });
		await expectReject("a runtime from a different omowright commit is refused", stage(stageArgs(join(root, "runtime-foreign"), { latestAssets: runtimeOverlayRoot, omowrightRuntime: runtimeDir })), "not the overlay-declared commit");
		await writeRuntime();
		const runtimeDroppedDir = join(root, "runtime-dropped");
		await copyTree(runtimeOut, runtimeDroppedDir);
		const runtimeDropped = JSON.parse(await readFile(join(runtimeDroppedDir, MANIFEST_NAME), "utf8"));
		runtimeDropped.skills.files = runtimeDropped.skills.files.filter((entry) => entry.path !== `${BROWSER_RUNTIME_TARGET_DIR}/index.js`);
		await writeFile(join(runtimeDroppedDir, MANIFEST_NAME), `${JSON.stringify(runtimeDropped, null, 2)}\n`);
		const runtimeDroppedResult = await verify(runtimeDroppedDir);
		check("a declared runtime file missing from the manifest is rejected", !runtimeDroppedResult.ok && runtimeDroppedResult.errors.some((error) => error.includes("browser runtime") && error.includes("index.js")));

		// The real repository's overlay must satisfy the same contract the fixture does.
		const realOverlay = await readLatestOverlay(join(realRepo, LATEST_ASSETS_DIR));
		check("the repository overlay declares a selection of skills", realOverlay.names.length > 0 && realOverlay.names.length === Object.keys(realOverlay.declared).length);
		check("the repository overlay selects the browser skill it declares a runtime for", realOverlay.browserRuntime === null || realOverlay.names.includes(realOverlay.browserRuntime.skill));
		const staleOverlay = await resolveLatestSkillSources(realOverlay).then(() => "", (error) => ` (${error.message})`);
		check(`the repository overlay declares the bytes of every skill file${staleOverlay}`, staleOverlay === "");
	} finally {
		await rm(root, { recursive: true, force: true });
	}
	const failed = results.filter((result) => !result.ok);
	console.log(`self-test: ${results.length - failed.length}/${results.length} passed`);
	return failed.length === 0;
}

// ---------- entry point ----------

async function main(argv) {
	let binary = null;
	let output = null;
	let astGrepBinary = null;
	let launcherBinary = null;
	let buildVersion = null;
	let repoRoot = null;
	let latestAssets = null;
	let gitBashBinary = null;
	let lspDaemonBinary = null;
	let desktopEngineBinary = null;
	let mhcLspBinary = null;
	let omowrightRuntime = null;
	let schema = null;
	let verifyOnly = null;
	let refreshExecs = null;
	let force = false;
	let self = false;
	let cursor = 0;
	const next = (flag) => {
		cursor += 1;
		if (cursor >= argv.length) usageError(`${flag} needs a value`);
		return argv[cursor];
	};
	for (cursor = 0; cursor < argv.length; cursor += 1) {
		const argument = argv[cursor];
		if (argument === "--binary") binary = next(argument);
		else if (argument === "--output") output = next(argument);
		else if (argument === "--ast-grep-binary") astGrepBinary = next(argument);
		else if (argument === "--launcher-binary") launcherBinary = next(argument);
		else if (argument === "--build-version") buildVersion = next(argument);
		else if (argument === "--repo-root") repoRoot = next(argument);
		else if (argument === "--latest-assets") latestAssets = next(argument);
		else if (argument === "--git-bash-binary") gitBashBinary = next(argument);
		else if (argument === "--lsp-daemon-binary") lspDaemonBinary = next(argument);
		else if (argument === "--mhc-lsp-binary") mhcLspBinary = next(argument);
		else if (argument === "--desktop-engine-binary") desktopEngineBinary = next(argument);
		else if (argument === "--omowright-runtime") omowrightRuntime = next(argument);
		else if (argument === "--schema") schema = next(argument);
		else if (argument === "--verify-only") verifyOnly = next(argument);
		else if (argument === "--refresh-executables") refreshExecs = next(argument);
		else if (argument === "--force") force = true;
		else if (argument === "--self-test") self = true;
		else if (argument === "--help" || argument === "-h") {
			usage();
			process.exit(0);
		} else usageError(`unknown argument: ${argument}`);
	}

	if (self) process.exit((await selfTest()) ? 0 : 1);
	if (verifyOnly !== null) {
		const result = await verify(resolve(verifyOnly));
		if (result.ok) {
			console.log(`package-native: ${resolve(verifyOnly)} verified (${manifestFileCount(result.manifest)} files)`);
			process.exit(0);
		}
		console.error(`package-native: verification failed for ${resolve(verifyOnly)}`);
		for (const error of result.errors) console.error(`  ${error}`);
		process.exit(1);
	}
	if (refreshExecs !== null) {
		const result = await refreshExecutables(resolve(refreshExecs));
		console.log(`package-native: refreshed ${result.manifest.executables.length} executable(s) and verified ${result.output} (${manifestFileCount(result.manifest)} files)`);
		process.exit(0);
	}
	if (binary === null || output === null) usageError("--binary and --output are required");
	// `--mhc-lsp-binary` is the documented spelling for the LSP daemon sibling; `--lsp-daemon-binary`
	// is kept as the older alias so an existing caller keeps working.
	const result = await stage({ binary, output, astGrepBinary, launcherBinary, buildVersion, repoRoot, force, latestAssets, gitBashBinary, lspDaemonBinary: mhcLspBinary ?? lspDaemonBinary, desktopEngineBinary, omowrightRuntime, schema });
	console.log(`package-native: staged ${result.manifest.executables.length} executable(s), ${result.manifest.skills.names.length} skill(s) (${result.manifest.skills.files.length} files) and ${result.manifest.licenses.length} license(s) into ${result.output}`);
	console.log(`package-native: manifest ${result.manifestPath}`);
}

// Importing this module (tools/license-audit.mjs reuses LICENSE_FILES) must not run the CLI.
if (import.meta.main) {
	try {
		await main(process.argv.slice(2));
	} catch (error) {
		console.error(`package-native: ${error.message}`);
		process.exit(1);
	}
}
