#!/usr/bin/env node
// Validate the updater manifest generated for a tagged release before it is
// published or copied to the preview feed.
//
// With --verify-artifacts DIR, each platform signature is verified
// cryptographically (minisign Ed25519 + BLAKE2b-512 file prehash and trusted
// comment signature) against the updater public key in tauri.conf.json.
import { createHash, createPublicKey, verify as cryptoVerify } from "node:crypto";
import { existsSync, readFileSync, statSync } from "node:fs";
import { basename, join, resolve } from "node:path";
import { dirname, resolve as resolvePath } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolvePath(dirname(fileURLToPath(import.meta.url)), "..");

const [manifestPath, tag, ...rest] = process.argv.slice(2);
if (!manifestPath || !tag?.startsWith("v")) {
  console.error(
    "usage: verify-updater-manifest.mjs latest.json vX.Y.Z[-prerelease] [--verify-artifacts DIR] [--pubkey-config PATH]",
  );
  process.exit(2);
}

let verifyDir = null;
let pubkeyConfig = join(root, "desktop", "src-tauri", "tauri.conf.json");
for (let i = 0; i < rest.length; i++) {
  if (rest[i] === "--verify-artifacts") {
    verifyDir = rest[++i];
  } else if (rest[i] === "--pubkey-config") {
    pubkeyConfig = rest[++i];
  } else {
    console.error(`unknown argument: ${rest[i]}`);
    process.exit(2);
  }
}

const expectedVersion = tag.slice(1);
const requiredPlatforms = [
  "darwin-aarch64",
  "darwin-x86_64",
  "linux-x86_64",
  "linux-x86_64-deb",
];

let manifest;
try {
  manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
} catch (error) {
  console.error(`cannot parse ${manifestPath}: ${error.message}`);
  process.exit(1);
}

if (manifest.version !== expectedVersion) {
  console.error(`manifest version ${manifest.version} != ${expectedVersion}`);
  process.exit(1);
}

function decodeMinisignSignature(text) {
  const lines = text.trimEnd().split(/\r?\n/);
  if (lines.length < 4) throw new Error("expected 4-line minisign signature text");
  const signature = Buffer.from(lines[1], "base64");
  const trustedComment = lines[2];
  const globalSignature = Buffer.from(lines[3], "base64");
  return { signature, trustedComment, globalSignature };
}

function loadMinisignPublicKey() {
  const config = JSON.parse(readFileSync(pubkeyConfig, "utf8"));
  const raw = config?.plugins?.updater?.pubkey;
  if (typeof raw !== "string" || raw.trim().length === 0) {
    throw new Error(`missing plugins.updater.pubkey in ${pubkeyConfig}`);
  }
  const decoded = Buffer.from(raw, "base64").toString("utf8");
  const lines = decoded.trimEnd().split(/\r?\n/);
  if (lines.length < 2) throw new Error("expected minisign public key text");
  const publicKey = Buffer.from(lines[1], "base64");
  if (publicKey.length !== 42 || publicKey.subarray(0, 2).toString("ascii") !== "Ed") {
    throw new Error("unsupported updater public key format");
  }
  return { keyId: publicKey.subarray(2, 10), raw: publicKey.subarray(10) };
}

function verifyMinisignFile(filePath, signatureB64, key) {
  const decoded = Buffer.from(signatureB64, "base64").toString("utf8");
  const { signature, trustedComment, globalSignature } = decodeMinisignSignature(decoded);
  const alg = signature.subarray(0, 2).toString("ascii");
  if (signature.length !== 74 || (alg !== "Ed" && alg !== "ED")) {
    throw new Error("unsupported updater signature format");
  }
  if (!signature.subarray(2, 10).equals(key.keyId)) {
    throw new Error("signature key id does not match the configured public key");
  }
  const der = Buffer.concat([
    Buffer.from("302a300506032b6570032100", "hex"),
    key.raw,
  ]);
  const publicKey = createPublicKey({ key: der, format: "der", type: "spki" });
  const file = readFileSync(filePath);
  const fileHash = createHash("blake2b512").update(file).digest();
  const fileSig = signature.subarray(10);
  if (!cryptoVerify(null, fileHash, publicKey, fileSig)) {
    throw new Error("file signature does not match artifact bytes");
  }
  const trustedPayload = Buffer.concat([
    fileSig,
    Buffer.from(trustedComment.replace(/^trusted comment: /, "")),
  ]);
  if (!cryptoVerify(null, trustedPayload, publicKey, globalSignature)) {
    throw new Error("trusted-comment signature is invalid");
  }
}

let failed = false;
let key = null;
if (verifyDir) {
  try {
    key = loadMinisignPublicKey();
  } catch (error) {
    console.error(`cannot load updater public key: ${error.message}`);
    process.exit(1);
  }
}

const verifiedFiles = new Set();
for (const platform of requiredPlatforms) {
  const entry = manifest.platforms?.[platform];
  if (!entry) {
    console.error(`missing updater platform: ${platform}`);
    failed = true;
    continue;
  }
  if (typeof entry.url !== "string" || !entry.url.includes(`/releases/download/${tag}/`)) {
    console.error(`${platform} URL is not pinned to ${tag}: ${entry.url}`);
    failed = true;
  }
  if (typeof entry.signature !== "string" || entry.signature.trim().length === 0) {
    console.error(`${platform} has an empty updater signature`);
    failed = true;
  } else if (verifyDir) {
    const artifact = join(verifyDir, basename(new URL(entry.url).pathname));
    try {
      if (!existsSync(artifact)) {
        throw new Error(`artifact not found: ${artifact}`);
      }
      if (statSync(artifact).size === 0) throw new Error(`artifact is empty: ${artifact}`);
      if (!verifiedFiles.has(artifact)) {
        verifyMinisignFile(artifact, entry.signature, key);
        verifiedFiles.add(artifact);
      }
      console.log(`updater platform ok (signature verified): ${platform}`);
    } catch (error) {
      console.error(`${platform} signature verification failed: ${error.message}`);
      failed = true;
    }
  } else {
    console.log(`updater platform ok (signature shape only; pass --verify-artifacts to verify bytes): ${platform}`);
  }
}

if (failed) process.exit(1);
console.log(`updater manifest ok for ${tag}.`);
