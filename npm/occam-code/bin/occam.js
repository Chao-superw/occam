#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");
const path = require("node:path");
const os = require("node:os");
const fs = require("node:fs");

const PLATFORM_PACKAGES = {
  "darwin-arm64": "@occam-code/cli-darwin-arm64/occam",
  "darwin-x64": "@occam-code/cli-darwin-x64/occam",
  "linux-x64": "@occam-code/cli-linux-x64/occam",
  "linux-arm64": "@occam-code/cli-linux-arm64/occam",
  "win32-x64": "@occam-code/cli-win32-x64/occam.exe",
};

function resolveBinary() {
  const exeName = process.platform === "win32" ? "occam.exe" : "occam";
  const key = `${process.platform}-${process.arch}`;
  const pkgBin = PLATFORM_PACKAGES[key];
  if (pkgBin) {
    try {
      return require.resolve(pkgBin);
    } catch {
      // Fall back to Cargo / local development binary with warning.
    }
  }

  const localRelease = path.resolve(
    __dirname,
    "..",
    "..",
    "..",
    "target",
    "release",
    exeName
  );
  if (fs.existsSync(localRelease)) {
    return localRelease;
  }

  const cargoHomeBin = path.join(os.homedir(), ".cargo", "bin", exeName);
  if (fs.existsSync(cargoHomeBin)) {
    console.error(
      `[occam] warning: prebuilt package for ${key} not installed; falling back to ${cargoHomeBin}`
    );
    return cargoHomeBin;
  }

  console.error(
    `occam: prebuilt binary not found for ${key}. Install via 'cargo install --git https://github.com/Chao-superw/occam --locked' or download from GitHub Releases.`
  );
  process.exit(1);
}

const bin = resolveBinary();
const result = spawnSync(bin, process.argv.slice(2), { stdio: "inherit" });
if (result.error) {
  console.error(`occam: failed to execute ${bin}: ${result.error.message}`);
  process.exit(1);
}
process.exit(result.status ?? 1);
