#!/usr/bin/env node
// Self-check for verify-updater-manifest.mjs cryptographic verification.
import { execFileSync } from "node:child_process";
import { generateKeyPairSync, sign, createHash } from "node:crypto";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const script = resolve(dirname(fileURLToPath(import.meta.url)), "verify-updater-manifest.mjs");
const dir = mkdtempSync(join(tmpdir(), "verify-updater-"));
try {
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  const raw = publicKey.export({ format: "der", type: "spki" }).subarray(-32);
  const keyId = Buffer.from("0102030405060708", "hex");
  const pubLine = Buffer.concat([Buffer.from("Ed"), keyId, raw]).toString("base64");
  const pubText =
    "untrusted comment: minisign public key: 0807060504030201\n" + pubLine + "\n";
  const pubkey = Buffer.from(pubText).toString("base64");
  const config = join(dir, "tauri.conf.json");
  writeFileSync(config, JSON.stringify({ plugins: { updater: { pubkey } } }));

  const artifacts = join(dir, "artifacts");
  mkdirSync(artifacts);
  const names = [
    "Seneschal_aarch64.app.tar.gz",
    "Seneschal_x64.app.tar.gz",
    "Seneschal_amd64.AppImage",
    "Seneschal_amd64.deb",
  ];
  const platforms = {};
  for (const [i, platform] of ["darwin-aarch64", "darwin-x86_64", "linux-x86_64", "linux-x86_64-deb"].entries()) {
    const name = names[i];
    const data = Buffer.from(`artifact-${platform}\n`);
    writeFileSync(join(artifacts, name), data);
    const sig = sign(null, createHash("blake2b512").update(data).digest(), privateKey);
    const trusted = `trusted comment: timestamp:123\tfile:${name}\tversion:0.1.0-test`;
    const globalSig = sign(null, Buffer.concat([sig, Buffer.from(trusted.replace(/^trusted comment: /, ""))]), privateKey);
    const sigText = [
      "untrusted comment: signature from tauri secret key",
      Buffer.concat([Buffer.from("ED"), keyId, sig]).toString("base64"),
      trusted,
      globalSig.toString("base64"),
    ].join("\n") + "\n";
    platforms[platform] = {
      signature: Buffer.from(sigText).toString("base64"),
      url: `https://github.com/x/y/releases/download/v0.1.0-test/${name}`,
    };
  }
  const manifest = join(dir, "latest.json");
  writeFileSync(manifest, JSON.stringify({ version: "0.1.0-test", platforms }));

  const run = (extra = []) =>
    execFileSync(process.execPath, [script, manifest, "v0.1.0-test", "--pubkey-config", config, ...extra], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    });

  // Valid signatures pass.
  run(["--verify-artifacts", artifacts]);
  console.log("PASS valid manifest + signatures");

  // Corrupted bytes must fail.
  const deb = join(artifacts, names[3]);
  const good = readFileSync(deb);
  const corrupt = Buffer.from(good);
  corrupt[0] ^= 0xff;
  writeFileSync(deb, corrupt);
  let failed = false;
  try {
    run(["--verify-artifacts", artifacts]);
  } catch {
    failed = true;
  }
  if (!failed) throw new Error("corrupted artifact unexpectedly verified");
  console.log("PASS corrupted artifact rejected");

  // Wrong signature/key must fail.
  writeFileSync(deb, good);
  const other = generateKeyPairSync("ed25519");
  const otherRaw = other.publicKey.export({ format: "der", type: "spki" }).subarray(-32);
  const otherPub = Buffer.from(
    "untrusted comment: minisign public key: 0807060504030201\n" +
      Buffer.concat([Buffer.from("Ed"), keyId, otherRaw]).toString("base64") + "\n",
  ).toString("base64");
  writeFileSync(config, JSON.stringify({ plugins: { updater: { pubkey: otherPub } } }));
  failed = false;
  try {
    run(["--verify-artifacts", artifacts]);
  } catch {
    failed = true;
  }
  if (!failed) throw new Error("wrong public key unexpectedly verified");
  console.log("PASS wrong signature/key rejected");
} finally {
  rmSync(dir, { recursive: true, force: true });
}
