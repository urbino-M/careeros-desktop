// Inspect the actual packaged payload; source runtime folders may contain tools
// for multiple platforms, but the installed application must contain only its own.
import { readdirSync, readFileSync, statSync } from 'node:fs';
import { execFileSync } from 'node:child_process';
import { join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';

export function verifyBundleResources(bundleRoot, platform = process.platform) {
  const native = {
    darwin: ['typst', 'careeros-interview-audio'],
    win32: ['typst.exe', 'onnxruntime.dll'],
    linux: ['codex', 'codex-code-mode-host', 'typst', 'libonnxruntime.so.1.23.2'],
  }[platform];
  if (!native) throw new Error(`Unsupported bundle platform: ${platform}`);
  const resourceRoot = platform === 'darwin' ? join(bundleRoot, 'Contents/Resources') : bundleRoot;
  const runtime = join(resourceRoot, 'resources/runtime');
  const licenses = ['CODEX-LICENSE', 'TYPST-LICENSE', 'INTERVIEW-ONNX-LICENSE'];
  const allowed = new Set([...native, ...licenses, 'interview-semantic']);
  const pin = JSON.parse(readFileSync(new URL('./codex-runtime.json', import.meta.url), 'utf8'));
  const spec = pin.targets[platform];
  const packageName = `codex-${platform}`;
  if (spec) allowed.add(packageName);
  const unexpected = readdirSync(runtime).filter(name => !allowed.has(name));
  if (unexpected.length) throw new Error(`Unexpected packaged runtime files: ${unexpected.join(', ')}`);
  const required = [
    ...[...native, ...licenses].map(name => join(runtime, name)),
    ...['model_optimized.onnx', 'tokenizer.json', 'config.json', 'special_tokens_map.json',
      'tokenizer_config.json', 'manifest.json', 'LICENSE', 'README.md']
      .map(name => join(runtime, 'interview-semantic', name)),
    ...['cv.typ', 'cover-letter.typ', 'interview-report.typ']
      .map(name => join(resourceRoot, 'resources/templates', name)),
    ...['postdoc-application-agent', 'internship-application-agent']
      .map(name => join(resourceRoot, 'resources/skills', name, 'SKILL.md')),
  ];
  if (spec) {
    const root = join(runtime, packageName);
    const manifest = JSON.parse(readFileSync(join(root, 'codex-package.json'), 'utf8'));
    if (manifest.version !== pin.version || manifest.target !== spec.target || manifest.variant !== 'codex') {
      throw new Error('Unexpected bundled Codex package version or target');
    }
    const files = [...Object.keys(spec.files), 'codex-resources/NOTICE', 'codex-resources/ripgrep-LICENSE-MIT.txt'];
    required.push(...files.map(name => join(root, name)));
    const extra = readdirSync(root, { recursive: true, withFileTypes: true })
      .filter(entry => !entry.isDirectory())
      .map(entry => relative(root, join(entry.parentPath, entry.name)).split(sep).join('/'))
      .filter(name => !files.includes(name));
    if (extra.length) throw new Error(`Unexpected Codex resources: ${extra.join(', ')}`);
    if (platform === process.platform) {
      const suffix = platform === 'win32' ? '.exe' : '';
      const invoke = (file, flag) => execFileSync(join(root, file + suffix), [flag],
        { encoding: 'utf8', timeout: 15000, windowsHide: true }).trim();
      const version = invoke('bin/codex', '--version');
      if (version !== `codex-cli ${pin.version}`) throw new Error(`Unexpected CLI version: ${version}`);
      for (const name of ['codex-code-mode-host', 'codex-exec-server']) invoke(`bin/${name}`, '--help');
      invoke('codex-path/rg', '--version');
      console.log(`${version} and bundled helpers started`);
    }
  }
  if (platform === 'darwin') required.push(join(bundleRoot, 'Contents/Frameworks/libonnxruntime.1.23.2.dylib'));
  for (const path of required) {
    const info = statSync(path, { throwIfNoEntry: false });
    if (!info?.isFile() || info.size === 0) throw new Error(`Missing or empty packaged resource: ${path}`);
  }
  const totalBytes = directoryBytes(bundleRoot);
  console.log(`${platform} packaged resources passed; ${(totalBytes / 1024 / 1024).toFixed(1)} MiB unpacked`);
  return totalBytes;
}

function directoryBytes(path) {
  return readdirSync(path, { withFileTypes: true }).reduce((total, entry) => {
    const child = join(path, entry.name);
    return total + (entry.isDirectory() ? directoryBytes(child) : entry.isFile() ? statSync(child).size : 0);
  }, 0);
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  if (!process.argv[2]) throw new Error('Usage: node script/verify_bundle_resources.mjs /path/to/bundle [darwin|win32|linux]');
  verifyBundleResources(resolve(process.argv[2]), process.argv[3]);
}
