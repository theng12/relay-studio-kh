// Local web assets only; this does not invoke Rust, a native packager or OS services.
import { readFile, writeFile, mkdir, copyFile, mkdtemp, rename } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import { prepareExtensionResources } from './extension-resources.mjs';
import { guardBundleAgainstRepos, stagePinnedPayloads } from './extension-sources.mjs';
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { resolve } from 'node:path';

const root = fileURLToPath(new URL('..', import.meta.url));
const version = (await readFile(resolve(root, 'VERSION'), 'utf8')).trim();
const native = JSON.parse(await readFile(resolve(root, 'src-tauri/tauri.conf.json'), 'utf8'));
if (native.version !== version) throw new Error('Native and Relay versions must match.');
const sharedCandidates = [
  process.env.KH_SHARED_UI && resolve(process.env.KH_SHARED_UI),
  resolve(root, '../../Shared Tools/kh-shared-ui'),
  resolve(root, '../../../developer-system/update-studio-kh/app/packaging/shared-ui'),
].filter(Boolean);
const shared = sharedCandidates.find((candidate) => existsSync(resolve(candidate, 'whats-new.py')));
if (!shared) {
  throw new Error('Shared KH UI tools (whats-new.py) are missing. Set KH_SHARED_UI to their folder.');
}
const python = process.env.RELAY_PYTHON || (process.platform === 'win32' ? 'python' : 'python3');
const releases = JSON.parse(execFileSync(python, ['-I', '-X', 'utf8', resolve(shared, 'whats-new.py'), resolve(root, 'CHANGELOG.md')], { encoding: 'utf8' }));
if (releases[0]?.version !== version) throw new Error('VERSION and the newest CHANGELOG entry must match.');
const catalogPath = resolve(root, 'desktop/extensions.json');
// A bundle that is behind its extension repo, or would drop the Gateway account module,
// fails the build instead of shipping quietly.
guardBundleAgainstRepos({ catalogPath, root });
const staging = await mkdtemp(resolve(root, '.desktop-resources-'));
const resources = resolve(staging, 'prepared');
const payloadRoot = process.env.RELAY_EXTENSION_PAYLOADS ? resolve(process.env.RELAY_EXTENSION_PAYLOADS) : resolve(staging, 'payloads');
if (!process.env.RELAY_EXTENSION_PAYLOADS) stagePinnedPayloads({ catalogPath, root, outputRoot: payloadRoot });
await prepareExtensionResources({ catalogPath, outputRoot: resources, payloadRoot, requireComplete: process.argv.includes('--require-complete') });
const resourceIndex = JSON.parse(await readFile(resolve(resources, 'extensions/index.json'), 'utf8'));
try { await rename(resolve(root, 'desktop-resources'), resolve(staging, 'previous')); } catch (error) { if (error.code !== 'ENOENT') throw error; }
await rename(resources, resolve(root, 'desktop-resources'));
const output = resolve(root, 'desktop-dist');
await mkdir(output, { recursive: true });
const html = await readFile(resolve(root, 'desktop/index.html'), 'utf8');
await writeFile(resolve(output, 'index.html'), html.replace(/\s*<!-- RELAY_STYLE -->\n?/, '\n'));
for (const name of ['app.mjs', 'accounts.mjs', 'browsers.mjs', 'overview.mjs', 'shell.mjs', 'recovery.mjs', 'setup.mjs', 'desktop.css']) await copyFile(resolve(root, 'desktop', name), resolve(output, name));
await copyFile(resolve(root, 'src-tauri/icons/64x64.png'), resolve(output, 'relay-mark.png'));
execFileSync(python, ['-I', '-X', 'utf8', resolve(root, 'scripts/make-icon.py'), resolve(root, 'src-tauri/icons')], { stdio: 'inherit' });
await writeFile(resolve(output, 'app-info.mjs'), `export default ${JSON.stringify({ version, releases })};\n`);
await writeFile(resolve(output, 'extension-info.mjs'), `export default ${JSON.stringify(resourceIndex)};\n`);
console.info(`Prepared desktop web assets ${version}; native build not run.`);
