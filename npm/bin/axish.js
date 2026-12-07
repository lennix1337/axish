#!/usr/bin/env node
"use strict";

const fs = require("node:fs");
const path = require("node:path");
const { spawnSync } = require("node:child_process");

const binPath = path.join(__dirname, "..", "vendor", "axish.exe");

if (!fs.existsSync(binPath)) {
  console.error(
    `[axish] binary not found at ${binPath}. Re-run without --ignore-scripts or run: node "${path.join(__dirname, "..", "scripts", "postinstall.js")}"`
  );
  process.exit(1);
}

const res = spawnSync(binPath, process.argv.slice(2), { stdio: "inherit" });
if (res.error) {
  console.error(`[axish] failed to launch ${binPath}: ${res.error.message}`);
  process.exit(1);
}
process.exit(res.status ?? 1);
