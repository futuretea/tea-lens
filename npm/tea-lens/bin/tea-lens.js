#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");

const PLATFORMS = {
  "darwin:arm64": {
    pkg: "@futuretea/tea-lens-darwin-arm64",
    bin: "bin/tea-lens",
  },
  "darwin:x64": {
    pkg: "@futuretea/tea-lens-darwin-x64",
    bin: "bin/tea-lens",
  },
  "linux:x64": {
    pkg: "@futuretea/tea-lens-linux-x64-gnu",
    bin: "bin/tea-lens",
  },
  "linux:arm64": {
    pkg: "@futuretea/tea-lens-linux-arm64-gnu",
    bin: "bin/tea-lens",
  },
  "win32:x64": {
    pkg: "@futuretea/tea-lens-win32-x64-msvc",
    bin: "bin/tea-lens.exe",
  },
};

function isLinuxMusl() {
  if (process.platform !== "linux") return false;
  try {
    const report = process.report && process.report.getReport ? process.report.getReport() : null;
    return Boolean(report && report.header && !report.header.glibcVersionRuntime);
  } catch {
    return false;
  }
}

function resolveBinaryPath() {
  const override = typeof process.env.TEA_LENS_BIN === "string" ? process.env.TEA_LENS_BIN.trim() : "";
  if (override) {
    return override;
  }
  const key = `${process.platform}:${process.arch}`;
  const target = PLATFORMS[key];
  if (!target) {
    console.error(
      `tea-lens: unsupported platform ${process.platform}/${process.arch}. ` +
        `Download a binary or build from source: https://github.com/futuretea/tea-lens`
    );
    process.exit(1);
  }
  try {
    return require.resolve(`${target.pkg}/${target.bin}`);
  } catch {
    if (isLinuxMusl()) {
      console.error(
        `tea-lens: prebuilt Linux npm packages require glibc (musl/Alpine is not prebuilt yet). ` +
          `Build from source with 'cargo install --git https://github.com/futuretea/tea-lens' ` +
          `or set TEA_LENS_BIN to a custom binary.`
      );
    } else {
      console.error(
        `tea-lens: platform package '${target.pkg}' is not installed ` +
          `(ensure optionalDependencies are enabled when installing @futuretea/tea-lens).`
      );
    }
    process.exit(1);
  }
}

const binPath = resolveBinaryPath();
const result = spawnSync(binPath, process.argv.slice(2), { stdio: "inherit" });

if (result.error) {
  console.error(`tea-lens: failed to execute '${binPath}': ${result.error.message}`);
  process.exit(1);
}
if (result.signal) {
  process.kill(process.pid, result.signal);
}
process.exit(result.status ?? 1);
