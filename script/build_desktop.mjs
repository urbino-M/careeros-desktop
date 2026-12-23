#!/usr/bin/env node
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const config = JSON.parse(readFileSync(new URL("../src-tauri/tauri.conf.json", import.meta.url), "utf8"));
const runtimeDir = new URL("../src-tauri/resources/runtime/", import.meta.url);
const prepareCodexRuntime = spawnSync(process.env.PYTHON || (process.platform === "win32" ? "python" : "python3"),
  [fileURLToPath(new URL("./prepare_codex_host.py", import.meta.url))], { cwd: root, stdio: "inherit" });
if (prepareCodexRuntime.error) throw prepareCodexRuntime.error;
if (prepareCodexRuntime.status !== 0) throw new Error("Codex runtime preparation failed");
const runtimeLibrary = process.platform === "darwin" ? "libonnxruntime.1.23.2.dylib"
  : process.platform === "win32" ? "onnxruntime.dll" : "libonnxruntime.so.1.23.2";
const requiredResources = ["interview-semantic/model_optimized.onnx", "interview-semantic/tokenizer.json",
  "interview-semantic/config.json", "interview-semantic/special_tokens_map.json",
  "interview-semantic/tokenizer_config.json", "interview-semantic/LICENSE",
  "interview-semantic/manifest.json", "INTERVIEW-ONNX-LICENSE", runtimeLibrary];
if (requiredResources.some((name) => !existsSync(new URL(name, runtimeDir)))) {
  process.stdout.write("Preparing the pinned local interview model and ONNX runtime…\n");
  const python = process.env.PYTHON || (process.platform === "win32" ? "python" : "python3");
  const prepared = spawnSync(python, [fileURLToPath(new URL("./prepare_interview_runtime.py", import.meta.url))], { cwd: root, stdio: "inherit" });
  if (prepared.error) throw prepared.error;
  if (prepared.status !== 0 || requiredResources.some((name) => !existsSync(new URL(name, runtimeDir)))) {
    throw new Error("Interview runtime preparation failed; see script/prepare_interview_runtime.py");
  }
}
const passedArgs = process.argv.slice(2);
let configuredIdentity = config.bundle.macOS.signingIdentity;
let unknownOverride = false;
let explicitIdentity = false;
for (let index = 0; index < passedArgs.length; index++) {
  const value = passedArgs[index];
  const override = value === "--config" || value === "-c" ? passedArgs[++index]
    : value.startsWith("--config=") ? value.slice("--config=".length) : null;
  if (!override) continue;
  try {
    const parsed = override.trimStart().startsWith("{") ? JSON.parse(override)
      : JSON.parse(readFileSync(resolve(root, override), "utf8"));
    if (parsed.bundle?.macOS?.signingIdentity != null) {
      configuredIdentity = parsed.bundle.macOS.signingIdentity;
      explicitIdentity = true;
    }
  } catch { unknownOverride = true; }
}
const localSigning = new URL("../src-tauri/tauri.local-signing.json", import.meta.url);
// This ignored workstation config never changes CI/release defaults; an
// explicit command config or APPLE_SIGNING_IDENTITY takes precedence.
const useLocalSigning = process.platform === "darwin" && !process.env.APPLE_SIGNING_IDENTITY &&
  !explicitIdentity && !unknownOverride && existsSync(localSigning);
const args = ["build"];
if (useLocalSigning) {
  const local = JSON.parse(readFileSync(localSigning, "utf8"));
  const identity = local.bundle?.macOS?.signingIdentity;
  if (typeof identity !== "string" || !identity || local.bundle.macOS.hardenedRuntime !== false) {
    throw new Error("Local signing config needs a signingIdentity and hardenedRuntime: false");
  }
  configuredIdentity = identity;
  args.push("--config", fileURLToPath(localSigning));
}
args.push(...passedArgs);
const identity = process.env.APPLE_SIGNING_IDENTITY || (unknownOverride ? undefined : configuredIdentity);
// Ad-hoc signatures have no Team ID, so macOS library validation cannot match
// the App to its bundled ONNX library. This override is only for local ad-hoc
// builds. Developer ID builds keep the normal hardened-runtime configuration
// and Tauri signs the library in Contents/Frameworks with the same identity.
if (process.platform === "darwin" && identity === "-") {
  args.push("--config", JSON.stringify({ bundle: { macOS: { hardenedRuntime: false } } }));
}
const command = fileURLToPath(new URL("../node_modules/@tauri-apps/cli/tauri.js", import.meta.url));
const result = spawnSync(process.execPath, [command, ...args], { cwd: root, stdio: "inherit" });
if (result.error) throw result.error;
process.exit(result.status ?? 1);
