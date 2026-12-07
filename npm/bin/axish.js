#!/usr/bin/env node
"use strict";

const { spawnSync } = require("node:child_process");
const { ensureBinary } = require("../scripts/postinstall");

ensureBinary()
  .then((binPath) => {
    const res = spawnSync(binPath, process.argv.slice(2), { stdio: "inherit" });
    if (res.error) {
      console.error(`[axish] failed to launch ${binPath}: ${res.error.message}`);
      process.exit(1);
    }
    process.exit(res.status ?? 1);
  })
  .catch((err) => {
    console.error(`[axish] bootstrap failed: ${err.message}`);
    process.exit(1);
  });
