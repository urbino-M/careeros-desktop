# Third-Party Software Notices

This project includes or may distribute third-party software components. Those
components remain subject to their respective licenses. The MIT License in the
repository root covers only the original source code of CareerOS; it does not
relicense any component identified below.

## OpenAI Codex CLI

Component: OpenAI Codex CLI

Upstream project: [openai/codex](https://github.com/openai/codex)

CareerOS uses the Codex App Server protocol. Each supported desktop build
ships the CLI, code-mode host and exec server from one official
[Codex release](https://github.com/openai/codex/releases/tag/rust-v0.180.0).
Windows also ships the matching command runner and sandbox setup tools.
The build verifies the archive and each selected file against
[`script/codex-runtime.json`](script/codex-runtime.json). That manifest records
the SHA256 of each executable, including the helpers. The build omits the
optional upstream voice package. CareerOS uses its own interview audio helper.

The following hashes describe the unmodified release inputs. Signing the
macOS application may change signature metadata.

### Apple Silicon build record

```text
Component: OpenAI Codex CLI
Version: 0.180.0
Upstream tag: rust-v0.180.0
Platform: aarch64-apple-darwin
Archive: codex-package-aarch64-apple-darwin.tar.gz
Archive SHA256: 5f97f7d00c22de7823bfd2da5561a0f76c444749b7b0917fd6ffaa33831934b1
SHA256: 80203a1d83c9e8ec14ae4089f33adc3cd0d9df1007498cb129f14b2fe811316c
License: Apache-2.0
Modified: No
```

### Windows x64 build record

```text
Component: OpenAI Codex CLI
Version: 0.180.0
Upstream tag: rust-v0.180.0
Platform: x86_64-pc-windows-msvc
Archive: codex-package-x86_64-pc-windows-msvc.tar.gz
Archive SHA256: d2a45511115ca306fe7827d55e202af3ac25a200962a6ac4cdbb35a621dcfa8b
SHA256: 1ced3037c27ab68bd7e53e7ef5801293fea743ec7474b6318d2788c8d0bbf9a2
License: Apache-2.0
Modified: No
```

Copyright 2025 OpenAI. The upstream NOTICE retains attribution for code
derived from Ratatui. The distribution includes the Apache-2.0 license and
NOTICE. See [LICENSE](licenses/openai-codex-LICENSE.txt) and
[NOTICE](licenses/openai-codex-NOTICE.txt).

## ripgrep

The official Codex packages also contain [ripgrep](https://github.com/BurntSushi/ripgrep)
under `codex-path`. CareerOS distributes these unmodified binaries under
the [MIT license](licenses/ripgrep-LICENSE-MIT.txt). The runtime includes
the license text, and the Codex manifest records both binary hashes.

## Typst CLI

Component: Typst CLI

Upstream project: [typst/typst](https://github.com/typst/typst)

Distribution: Each production Tauri bundle includes the Typst CLI binary for
its target platform under `src-tauri/resources/runtime/`. Release automation
downloads the pinned official upstream archive and verifies both its archive
and extracted executable SHA256 before packaging. CareerOS invokes Typst as a
separate process to render application materials.

### Apple Silicon build record

```text
Component: Typst CLI
Version: 0.15.1
Upstream tag: v0.15.1
Platform: aarch64-apple-darwin (Apple Silicon)
SHA256: 7c4a136b377f3689400afe37b4f0fe3528d50faaa55cbb1106ac8a128f86ba1a
License: Apache-2.0
Modified: No
```

The `Modified: No` statement was verified by downloading the official
`typst-aarch64-apple-darwin.tar.xz` asset for `v0.15.1`, verifying the archive
SHA256 `48f62ed034aa3a7978309579ac6ca00045e2ef0da73114e8af27cfd8e74dc05a`,
and comparing the extracted executable byte-for-byte with the release input.
The macOS packaging step then replaces code-signature metadata with an ad-hoc
signature so the complete application bundle can pass strict local validation;
it does not modify the executable code.

### Windows x64 build record

```text
Component: Typst CLI
Version: 0.15.1
Upstream tag: v0.15.1
Platform: x86_64-pc-windows-msvc
SHA256: 081217a463adb006f8894b44227fe4b9c9e91fc85f5463d5948e8370db9bb31e
License: Apache-2.0
Modified: No
```

The executable was extracted without modification from the official
`typst-x86_64-pc-windows-msvc.zip` asset for `v0.15.1`. Release automation
verifies the archive SHA256
`19ce3551153c2fe7ee9fa2f95208310c8f4d3209fedb699e0333faf8913f6736`
and the executable SHA256 shown above.

License files:

- `licenses/typst-LICENSE.txt`
- `licenses/typst-NOTICE.txt`

Typst CLI is not licensed under the CareerOS MIT License. Its upstream NOTICE
contains additional third-party attributions that remain applicable.

## Local interview search

CareerOS includes the quantized multilingual MiniLM model and tokenizer from
[Qdrant](https://huggingface.co/Qdrant/paraphrase-multilingual-MiniLM-L12-v2-onnx-Q/tree/faf4aa4225822f3bc6376869cb1164e8e3feedd0)
under Apache-2.0. The bundled `interview-semantic` directory includes its
license, model card and a file manifest with source URLs and SHA256 values.

[ONNX Runtime 1.23.2](https://github.com/microsoft/onnxruntime/tree/v1.23.2)
is distributed under the MIT License. The runtime directory includes
`INTERVIEW-ONNX-LICENSE`.

## Package-managed dependencies

CareerOS also depends on Rust crates and frontend packages identified by
`src-tauri/Cargo.lock` and `pnpm-lock.yaml`. These dependencies retain their own
licenses and are not relicensed by CareerOS. The direct dependencies resolved
for this repository use permissive MIT, Apache-2.0, ISC, or Unlicense terms.
The resolved Apple Silicon Rust normal/build dependency graph and installed
frontend package metadata showed no GPL, AGPL, LGPL, SSPL, or BUSL license in
the audit performed on 2026-09-02.

This focused notice is not a substitute for a generated software bill of
materials. A future multi-platform public release should generate and archive a
complete dependency notice/SBOM for the exact release lockfiles and target.

## Trademarks and service terms

OpenAI, Codex, ChatGPT, Typst, and other third-party names are used only to
describe compatibility, integration, and upstream origin. No affiliation or
endorsement is implied. Software licenses are separate from cloud-service
entitlements, account eligibility, provider terms, and API usage rights.
