// SPDX-License-Identifier: MIT
// Command-line behaviour of the shipped skill scripts that run on Node.

import { after, describe, it } from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SKILLS = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "../../assets/omo-latest/skills");
const scratch = fs.mkdtempSync(path.join(os.tmpdir(), "skill-scripts-"));
after(() => fs.rmSync(scratch, { recursive: true, force: true }));

const node = (script, ...args) => spawnSync("node", [script, ...args], { encoding: "utf8" });

describe("check-inline-page", () => {
  const scripts = path.join(SKILLS, "visualize", "scripts");
  const faulty = path.join(scratch, "faulty.html");
  fs.writeFileSync(faulty, '<script src="https://cdn.example/x.js"></script>');

  const assertReportsFault = (script) => {
    const r = node(script, faulty);
    assert.equal(r.status, 1, r.stderr);
    assert.match(r.stdout, /network/);
  };

  it("reports a faulty page with exit 1", () => assertReportsFault(path.join(scripts, "check-inline-page.mjs")));

  it("also checks when reached through a linked folder", () => {
    const link = path.join(scratch, "linked");
    fs.symlinkSync(scripts, link, "junction");
    assertReportsFault(path.join(link, "check-inline-page.mjs"));
  });

  it("passes the shipped example", () => {
    const r = node(path.join(scripts, "check-inline-page.mjs"), path.join(SKILLS, "visualize", "references", "example-chart.html"));
    assert.equal(r.status, 0, r.stdout + r.stderr);
  });
});

describe("source snapshot --command", () => {
  it("names the program that could not start", () => {
    const session = path.join(scratch, "session");
    const argv = JSON.stringify(["mhc-no-such-program"]);
    const r = node(path.join(SKILLS, "ulw-research", "scripts", "report-tools.mjs"), "source", "snapshot", "--id", "S1", "--command", argv, "--cwd", scratch, "--session-dir", session);
    assert.notEqual(r.status, 0);
    assert.match(r.stdout + r.stderr, /could not start mhc-no-such-program/);
    assert.equal(/use the \.exe/.test(r.stdout + r.stderr), process.platform === "win32");
    assert.equal(fs.existsSync(path.join(session, "sources", "S1")), false);
  });
});
