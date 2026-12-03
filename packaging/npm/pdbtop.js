#!/usr/bin/env node
// Runs the pdbtop binary from the package for this system, which npm
// installed as an optional dependency of pdbtop.
const { spawnSync } = require("node:child_process");
const path = require("node:path");

const name = `pdbtop-${process.platform}-${process.arch}`;
const exe = process.platform === "win32" ? "pdbtop.exe" : "pdbtop";

let dir;
try {
  dir = path.dirname(require.resolve(`${name}/package.json`));
} catch {
  console.error(`pdbtop has no build for ${process.platform} ${process.arch}.`);
  console.error("See https://github.com/jhtrace/pdbtop/releases");
  process.exit(1);
}

const result = spawnSync(path.join(dir, exe), process.argv.slice(2), {
  stdio: "inherit",
});
if (result.error) {
  console.error(result.error.message);
  process.exit(1);
}
process.exit(result.status ?? 1);
