import test from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';

const load = (path) => readFile(new URL(path, import.meta.url), 'utf8');

test('Relay loads its extensions into every Chrome it opens, without --load-extension', async () => {
  const manager = await load('../src-tauri/src/browser_manager.rs');
  const devtools = await load('../src-tauri/src/devtools.rs');
  const extensions = await load('../src-tauri/src/extensions.rs');
  const setup = await load('../desktop/setup.mjs');
  // Chrome 137+ ignores --load-extension. Installing and seeding happen in a short windowless
  // preparation run over the control pipe; the browser the owner signs in with has no flags.
  assert.doesNotMatch(manager, /--load-extension/, 'the removed Chrome flag is not used');
  assert.match(devtools, /Extensions\.loadUnpacked/, 'extensions are loaded through Chrome\'s own debug protocol');
  assert.match(devtools, /remote-debugging-pipe/, 'the control pipe is how Chrome accepts the command');
  assert.match(manager, /devtools\.load_unpacked/, 'a preparation run passes the extension folders to Chrome');
  assert.match(manager, /--headless=new/, 'preparation is windowless and never a browsing session');
  assert.match(manager, /loadable_extensions\(&shared\.app\)/, 'only available, enabled extensions are loaded');
  assert.match(extensions, /fn loadable_extensions/, 'the extension loader prepares folders on demand');
  assert.match(extensions, /fn set_extension_enabled/, 'the next launch follows the Extensions page choice');
  assert.match(setup, /Load in Relay’s browsers/, 'each extension has a visible load switch');
  assert.match(setup, /set_extension_enabled/, 'the switch is saved natively');
  assert.match(setup, /Show folder/, 'the prepared folder is reachable without typing a path');
  assert.match(setup, /manager_loaded_extensions/, 'the page can ask Chrome what it actually loaded');
});

test('Relay seeds bound workers into the extensions it opens, never inventing configuration', async () => {
  const manager = await load('../src-tauri/src/browser_manager.rs');
  const seeding = await load('../src-tauri/src/seeding.rs');
  const app = await load('../desktop/app.mjs');
  const html = await load('../desktop/index.html');
  const accounts = await load('../desktop/accounts.mjs');
  assert.match(manager, /seeding::seed_via_worker/, 'each prepared profile seeds its extensions and reads them back');
  assert.match(manager, /extension-workers\.json/, "worker tokens live in Relay's own data file");
  assert.match(manager, /manager-token\.json/, "the manager token lives in Relay's own data file");
  assert.doesNotMatch(seeding, /security_framework/, 'no Keychain path remains');
  const storage = await load('../src-tauri/src/storage.rs');
  assert.match(storage, /0o600/, 'credential files are readable only by this user');
  assert.match(seeding, /save_extension_worker/, 'the Gateway page saves a worker credential');
  assert.match(seeding, /imageGeneratorWorkMode/, 'image activation uses the panel-selected mode key');
  assert.match(seeding, /gatewayWorkerToken/, 'video/audio tokens go to their own storage key');
  assert.match(seeding, /not seeded — no worker id is bound/, 'a kind without a binding is named, not half-seeded');
  assert.match(seeding, /not seeded — no worker token saved/, 'a kind without a token is named');
  assert.match(app, /loadWorkerCredentials/, 'the Gateway page renders the credential rows');
  assert.match(html, /id="extension-workers"/, 'the card exists');
  assert.match(accounts, /Extension seeding/, 'each account row reports its seeding result');
});

test('Relay consumes the Gateway local pairing file and points itself at it', async () => {
  const pairing = await load('../src-tauri/src/pairing.rs');
  const native = await load('../src-tauri/src/lib.rs');
  const app = await load('../desktop/app.mjs');
  const html = await load('../desktop/index.html');
  assert.match(pairing, /gateway-endpoint\.json/, 'the pairing file is the documented location');
  assert.match(pairing, /extension-workers\/pair/, 'minting uses the narrow pairing endpoint only');
  assert.match(pairing, /gwp_/, 'only pairing tokens are accepted from the file');
  assert.match(native, /apply_pairing_url/, 'the launch path adopts the paired URL');
  assert.match(native, /pairing::autopair/, 'tokens are minted at launch off the UI thread');
  assert.match(app, /pairing_status/, 'the Gateway page shows the pairing state');
  assert.match(html, /id="pairing-file-state"/, 'one line, no wizard');
});

test('account rows name the next pairing step and the bulk action never dies', async () => {
  const accounts = await load('../desktop/accounts.mjs');
  const app = await load('../desktop/app.mjs');
  const native = await load('../src-tauri/src/lib.rs');
  const browser = await load('../src-tauri/src/browser_manager.rs');
  // 0.3.16 moved the fields behind ⋯ → Show details; the assertion follows the current copy.
  assert.match(accounts, /Add a worker ID: ⋯ → Show details/, 'the row names the fix, not a legend');
  assert.match(accounts, /Focus selected/, 'an open selection still acts by focusing');
  assert.match(accounts, /row\.addEventListener\('click'/, 'clicking the row runs its primary action');
  assert.match(app, /pairing_refresh/, 'opening the Gateway page re-runs pairing');
  assert.match(native, /pairing::pairing_refresh/, 'the refresh command is registered');
  assert.match(browser, /crate::pairing::autopair/, 'saving a worker id re-runs pairing at once');
});

test('the browser the owner signs in with is ordinary Chrome, with no debugging flags', async () => {
  const manager = await load('../src-tauri/src/browser_manager.rs');
  const launch = manager.slice(manager.indexOf('fn launch('), manager.indexOf('fn own_process_group'));
  assert.ok(launch.length > 0, 'the launch path is findable');
  assert.doesNotMatch(launch, /remote-debugging|unsafe-extension-debugging/, 'a browsing launch carries no debugging flags');
  assert.doesNotMatch(launch, /devtools::attach/, 'a browsing launch keeps no control pipe');
  assert.match(launch, /user_data_arg/, 'it still uses the account’s own profile folder');
  assert.match(manager, /prepare_profile/, 'installing and seeding happen in a separate preparation run');
});

test('a worker row can be tested, says saved-vs-verified, and never sits empty without a reason', async () => {
  const app = await load('../desktop/app.mjs');
  const html = await load('../desktop/index.html');
  const native = await load('../src-tauri/src/lib.rs');
  assert.match(app, /Test connection/, 'each row offers a live check');
  assert.match(app, /test_extension_worker/, 'the check asks the saved worker health route');
  assert.match(app, /not verified yet/, 'a saved token that has not been checked says so');
  assert.match(native, /Verified — Gateway answered as worker/, 'a passing check names the worker that answered');
  assert.match(native, /classify_worker_health/, 'a reply from the wrong worker is named, not smoothed over');
  assert.match(native, /Gateway refused this worker token/, 'a refused token says what to do');
  assert.match(native, /Gateway did not answer/, 'an unreachable Gateway is named');
  assert.match(html, /worker switch/, 'an empty Workers list is explained, not left blank');
  assert.match(html, /Verified — Gateway answered as worker/, 'the page says what a working row looks like');
});
