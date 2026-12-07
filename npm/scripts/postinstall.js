"use strict";

const crypto = require("node:crypto");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { execFileSync } = require("node:child_process");

const pkg = require("../package.json");

const REPO = "lennix1337/axish";
const ASSET_ZIP = "axish-x86_64-pc-windows-msvc.zip";
const ASSET_EXE = "axish.exe";

function sha256File(filePath) {
  const hash = crypto.createHash("sha256");
  hash.update(fs.readFileSync(filePath));
  return hash.digest("hex").toLowerCase();
}

function parseChecksums(text) {
  const map = new Map();
  for (const line of text.split(/\r?\n/)) {
    const m = line.trim().match(/^([0-9a-fA-F]{64})\s+\*?(.+)$/);
    if (m) {
      map.set(m[2].trim(), m[1].toLowerCase());
    }
  }
  return map;
}

async function downloadToFile(url, dest) {
  const res = await fetch(url, { redirect: "follow" });
  if (!res.ok) {
    throw new Error(`HTTP ${res.status} downloading ${url}`);
  }
  const buf = Buffer.from(await res.arrayBuffer());
  fs.writeFileSync(dest, buf);
}

async function main() {
  if (process.platform !== "win32" || process.arch !== "x64") {
    throw new Error(`axish supports Windows x64 only (got ${process.platform}/${process.arch})`);
  }

  const vendorDir = path.join(__dirname, "..", "vendor");
  const targetExe = path.join(vendorDir, ASSET_EXE);
  fs.mkdirSync(vendorDir, { recursive: true });

  const baseUrl = `https://github.com/${REPO}/releases/download/v${pkg.version}`;
  const sumsUrl = `${baseUrl}/SHA256SUMS.txt`;
  const zipUrl = `${baseUrl}/${ASSET_ZIP}`;

  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "axish-npm-"));
  const zipPath = path.join(tmpDir, ASSET_ZIP);

  try {
    const sumsRes = await fetch(sumsUrl, { redirect: "follow" });
    if (!sumsRes.ok) {
      throw new Error(`HTTP ${sumsRes.status} downloading ${sumsUrl}`);
    }
    const sums = parseChecksums(await sumsRes.text());
    const expectedZip = sums.get(ASSET_ZIP);
    const expectedExe = sums.get(ASSET_EXE);
    if (!expectedZip || !expectedExe) {
      throw new Error("SHA256SUMS.txt missing expected asset entries");
    }

    await downloadToFile(zipUrl, zipPath);
    const actualZip = sha256File(zipPath);
    if (actualZip !== expectedZip) {
      throw new Error(`zip checksum mismatch: expected ${expectedZip}, got ${actualZip}`);
    }

    try {
      execFileSync("tar", ["-xf", zipPath, "-C", vendorDir], { stdio: "ignore" });
    } catch {
      execFileSync(
        "pwsh",
        [
          "-NoProfile",
          "-Command",
          `Expand-Archive -Path '${zipPath.replace(/'/g, "''")}' -DestinationPath '${vendorDir.replace(/'/g, "''")}' -Force`,
        ],
        { stdio: "ignore" }
      );
    }

    const actualExe = sha256File(targetExe);
    if (actualExe !== expectedExe) {
      fs.rmSync(targetExe, { force: true });
      throw new Error(`exe checksum mismatch: expected ${expectedExe}, got ${actualExe}`);
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error(`[axish] postinstall failed: ${err.message}`);
  process.exit(1);
});
