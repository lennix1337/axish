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

function resolveBinaryLocation(releaseTag) {
  const vendorExe = path.join(__dirname, "..", "vendor", ASSET_EXE);
  if (fs.existsSync(vendorExe)) {
    return vendorExe;
  }
  const cacheBase =
    process.env.LOCALAPPDATA || path.join(os.homedir(), "AppData", "Local");
  const cacheExe = path.join(cacheBase, "axish", "npm-bin", releaseTag, ASSET_EXE);
  if (fs.existsSync(cacheExe)) {
    return cacheExe;
  }
  // Prefer vendor dir when writable, else user cache dir
  try {
    const vendorDir = path.dirname(vendorExe);
    fs.mkdirSync(vendorDir, { recursive: true });
    fs.accessSync(vendorDir, fs.constants.W_OK);
    return vendorExe;
  } catch {
    fs.mkdirSync(path.dirname(cacheExe), { recursive: true });
    return cacheExe;
  }
}

async function ensureBinary() {
  if (process.platform !== "win32" || process.arch !== "x64") {
    throw new Error(
      `axish supports Windows x64 only (got ${process.platform}/${process.arch})`
    );
  }

  const releaseVersion = pkg.axishRelease || pkg.version;
  const targetExe = resolveBinaryLocation(releaseVersion);
  if (fs.existsSync(targetExe)) {
    return targetExe;
  }

  const targetDir = path.dirname(targetExe);
  fs.mkdirSync(targetDir, { recursive: true });

  const baseUrl = `https://github.com/${REPO}/releases/download/v${releaseVersion}`;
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
      throw new Error(
        `zip checksum mismatch: expected ${expectedZip}, got ${actualZip}`
      );
    }

    try {
      execFileSync("tar", ["-xf", zipPath, "-C", targetDir], {
        stdio: "ignore",
      });
    } catch {
      execFileSync(
        "pwsh",
        [
          "-NoProfile",
          "-Command",
          `Expand-Archive -Path '${zipPath.replace(/'/g, "''")}' -DestinationPath '${targetDir.replace(/'/g, "''")}' -Force`,
        ],
        { stdio: "ignore" }
      );
    }

    const actualExe = sha256File(targetExe);
    if (actualExe !== expectedExe) {
      fs.rmSync(targetExe, { force: true });
      throw new Error(
        `exe checksum mismatch: expected ${expectedExe}, got ${actualExe}`
      );
    }
    return targetExe;
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
}

if (require.main === module) {
  ensureBinary().catch((err) => {
    console.error(`[axish] postinstall failed: ${err.message}`);
    process.exit(1);
  });
}

module.exports = { ensureBinary };
