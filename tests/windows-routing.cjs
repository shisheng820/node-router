// Offline Windows integration checks. Pass the built router binary. Uses only
// the running Node executable, its adjacent npm, and files in a disposable root.
'use strict';
const assert = require('node:assert/strict');
const { spawnSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

assert.equal(process.platform, 'win32', 'run on Windows with an official Node SDK');
const router = fs.realpathSync(process.argv[2]);
const hostNpmBin = path.join(path.dirname(process.execPath), 'node_modules', 'npm', 'bin');
for (const entry of ['npm', 'npx']) {
  assert.ok(fs.existsSync(path.join(hostNpmBin, entry + '-cli.js')), 'runner Node SDK needs bundled npm');
}
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'nr-corepack-'));
const root = path.join(tmp, 'data'), bin = path.join(tmp, 'bin'), project = path.join(tmp, 'project');
const system32 = path.join(process.env.SystemRoot, 'System32');
const entries = ['corepack', 'pnpm', 'pnpx', 'yarn', 'yarnpkg'];
const shims = ['node', 'npm', 'npx', ...entries, 'nodeenv'];
const envBase = Object.fromEntries(Object.entries(process.env).filter(([key]) =>
  !/^(?:path(?:ext)?$|NODE_|COREPACK_|NPM_|NoDefaultCurrentDirectoryInExePath$|ComSpec$)/i.test(key)));
Object.assign(envBase, {
  PATH: [bin, system32].join(';'), PATHEXT: '.EXE;.BAT;.CMD', ComSpec: path.join(system32, 'cmd.exe'),
  NODE_ROUTE_ROOT: root, NODE_ROUTE_VERSION: '22.0.0', NPM_CONFIG_OFFLINE: 'true',
  NPM_CONFIG_UPDATE_NOTIFIER: 'false', NPM_CONFIG_CACHE: path.join(tmp, 'npm-cache')
});
const probeJs = `console.log("ROUTE_PROBE " + JSON.stringify([
  process.env.COREPACK_DEFAULT_TO_LATEST, process.env.COREPACK_ENABLE_AUTO_PIN,
  process.env.NODE_ROUTE_VERSION, process.env.PATH.split(";")[0], __filename
]));`;
function write(f, text) {
  fs.mkdirSync(path.dirname(f), { recursive: true });
  fs.writeFileSync(f, text);
}
function run(file, args, add = {}, cwd = project) {
  const res = spawnSync(file, args, { cwd, env: { ...envBase, ...add }, encoding: 'utf8', timeout: 30_000 });
  if (res.error) throw res.error;
  assert.equal(res.status, 0, `${file}: ${res.stdout}\n${res.stderr}`);
  return res.stdout;
}
function sdkFor(v) {
  const sdk = path.join(root, 'versions', 'v' + v);
  fs.mkdirSync(sdk, { recursive: true });
  // Hard-link only the known host runtime; never write to this file.
  try { fs.linkSync(process.execPath, path.join(sdk, 'node.exe')); }
  catch { fs.copyFileSync(process.execPath, path.join(sdk, 'node.exe')); }
  for (const entry of ['npm', 'npx']) {
    const file = entry + '-cli.js';
    write(path.join(sdk, 'node_modules', 'npm', 'bin', file), 'require(' + JSON.stringify(path.join(hostNpmBin, file)) + ');');
  }
  return sdk;
}
const extEnv = { COREPACK_DEFAULT_TO_LATEST: '1', COREPACK_ENABLE_AUTO_PIN: '0' };
try {
  fs.mkdirSync(project);
  write(path.join(root, 'default'), '26.0.0');
  const sdk22 = sdkFor('22.0.0'), sdk26 = sdkFor('26.0.0');
  const bundled = path.join(sdk22, 'node_modules', 'corepack', 'dist');
  const managed = path.join(root, 'corepack', 'dist'), custom = path.join(tmp, 'explicit');
  const probe = path.join(project, 'probe.js');
  write(probe, probeJs);
  // This fixture wrapper, not anything found on the developer's PATH, will be
  // run by the real npm run implementation (the SDK stays first on PATH).
  write(path.join(sdk22, 'corepack.cmd'), '@echo off\r\n"%~dp0node.exe" "%~dp0node_modules\\corepack\\dist\\corepack.js"\r\n');
  const manifest = path.join(project, 'package.json');
  const manifestBytes = JSON.stringify({ name: 'nr-probe', version: '1.0.0', scripts: { probe: 'corepack' } });
  write(manifest, manifestBytes);
  run(router, ['setup', bin]);
  const doctor = (add, cwd) => run(path.join(bin, 'node-router.exe'), ['doctor'], add, cwd);
  const initial = doctor();
  assert.ok(initial.includes('[OK]   CMD PATH    : ' + shims.join(', ')));
  for (const role of ['current v22.0.0', 'default v26.0.0'])
    assert.ok(initial.includes('[WARN] Corepack: ' + role + ' (' + entries.join(', ') + '): Corepack unavailable'), initial);
  for (const entry of entries) write(path.join(bundled, entry + '.js'), probeJs);
  write(path.join(managed, 'pnpm.js'), probeJs);
  const partial = doctor();
  assert.ok(partial.includes('current v22.0.0 (' + entries.join(', ') + '): bundled at ' + bundled));
  assert.ok(partial.includes('default v26.0.0 (pnpm): managed fallback at ' + managed));
  assert.ok(partial.includes('[WARN] Corepack: default v26.0.0 (corepack, pnpx, yarn, yarnpkg)'));
  const invalid = doctor({ NODE_ROUTE_COREPACK_DIST: 'relative' });
  assert.ok(invalid.includes('current v22.0.0 (' + entries.join(', ') + '): bundled at '));
  assert.ok(invalid.includes('default v26.0.0 (' + entries.join(', ') + '): NODE_ROUTE_COREPACK_DIST must be an absolute path'));
  write(path.join(custom, 'corepack.js'), probeJs);
  const override = doctor({ NODE_ROUTE_COREPACK_DIST: custom });
  assert.ok(override.includes('(corepack): NODE_ROUTE_COREPACK_DIST at ' + custom));
  assert.ok(override.includes('(pnpm): NODE_ROUTE_COREPACK_DIST is missing ' + path.join(custom, 'pnpm.js')));
  for (const entry of entries) write(path.join(managed, entry + '.js'), probeJs);
  const one = doctor({ NODE_ROUTE_VERSION: '26.0.0' });
  assert.equal(one.split(/\r?\n/).filter(l => l.includes('] Corepack:')).length, 1);
  assert.ok(one.includes('current/default v26.0.0 (' + entries.join(', ') + '): managed fallback at '));

  // Discover files only: every "foreign" candidate is inert fixture content.
  const other = path.join(tmp, 'alternative'), foreign = path.join(tmp, 'external');
  run(router, ['setup', other]);
  for (const [name, ext] of [['npm','CMD'], ['npx','CMD'], ['pnpm','EXE'], ['yarn','BAT']])
    write(path.join(foreign, name + '.' + ext), 'INERT');
  write(path.join(foreign, 'corepack.exe'), 'MZnodeenv requires an absolute executable path\0NODE_ROUTE_VERSION');
  const badPath = { PATH: [foreign, bin, system32].join(';') };
  const bad = doctor(badPath);
  for (const [name, ext] of [['npm','CMD'], ['npx','CMD'], ['pnpm','EXE'], ['yarn','BAT']])
    assert.ok(bad.includes('CMD PATH ' + name + ': ' + path.join(foreign, name + '.' + ext) + ' (external command;'), bad);
  assert.match(bad, /CMD PATH corepack:.+\(legacy Node Router;/i);
  assert.match(doctor({ PATH: other }), /CMD PATH node:.+\(another Node Router installation;/i);
  write(path.join(foreign, 'npm.EXE'), 'INERT');
  assert.match(doctor({ ...badPath, PATHEXT: '.CMD;.EXE' }), /CMD PATH npm:.+npm\.CMD \(external/i);
  write(path.join(project, 'npm.CMD'), 'INERT');
  assert.match(doctor(badPath), /CMD PATH npm:.+npm\.CMD \(external command in the current directory/i);
  assert.match(doctor({ ...badPath, NoDefaultCurrentDirectoryInExePath: '1' }), /CMD PATH npm:.+npm\.EXE \(external command;/i);
  fs.rmSync(path.join(project, 'npm.CMD'));
  fs.rmSync(path.join(bin, 'pnpx.exe'));
  assert.ok(doctor().includes('CMD PATH pnpx: not found'));

  function assertRoutedPath(actual, expected) {
    // Do not let realpath mask the verbatim spelling that breaks npm. Only
    // normalize afterwards so the runner's short and long names compare equal.
    assert.ok(path.isAbsolute(actual) && !actual.startsWith('\\\\?\\'), actual);
    assert.equal(fs.realpathSync.native(actual), fs.realpathSync.native(expected));
  }
  function checkProbe(name, args, add, expected, sdk, script) {
    const out = run(path.join(bin, name + '.exe'), args, add);
    const line = out.split(/\r?\n/).find(x => x.startsWith('ROUTE_PROBE '));
    assert.ok(line, out);
    const fields = JSON.parse(line.slice('ROUTE_PROBE '.length));
    assert.equal(fields.length, 5);
    assert.deepEqual(fields.slice(0, 3), [...expected, add.NODE_ROUTE_VERSION || envBase.NODE_ROUTE_VERSION]);
    assertRoutedPath(fields[3], sdk);
    assertRoutedPath(fields[4], script);
  }
  const bundledScript = path.join(bundled, 'corepack.js');
  for (const [name, args, script] of [['corepack', [], bundledScript], ['node', [probe], probe],
    ['nodeenv', [process.execPath, probe], probe], ['npm', ['run', '--silent', 'probe'], bundledScript]]) {
    for (const [add, values] of [[{}, ['0', '0']], [extEnv, ['1', '0']],
      [{ COREPACK_ENABLE_AUTO_PIN: '1' }, ['0', '1']]]) {
      // npm adds node_modules/.bin entries before the inherited PATH for
      // lifecycle scripts; check which runtime actually executed inside the SDK.
      if (name === 'npm') {
        const out = run(path.join(bin, 'npm.exe'), args, add);
        const line = out.split(/\r?\n/).find(x => x.startsWith('ROUTE_PROBE '));
        assert.ok(line, out);
        const fields = JSON.parse(line.slice('ROUTE_PROBE '.length));
        assert.deepEqual(fields.slice(0, 3), [...values, envBase.NODE_ROUTE_VERSION]);
        assertRoutedPath(fields[4], script);
      } else checkProbe(name, args, add, values, sdk22, script);
    }
  }
  checkProbe('corepack', [], { NODE_ROUTE_VERSION: '26.0.0' }, ['0', '0'], sdk26, path.join(managed, 'corepack.js'));
  checkProbe('corepack', [], { NODE_ROUTE_VERSION: '26.0.0', NODE_ROUTE_COREPACK_DIST: custom },
    ['0', '0'], sdk26, path.join(custom, 'corepack.js'));
  // An explicit junction is a supported data root. Exercise the actual npm
  // lifecycle and JS entry arguments, not just a successful router lookup.
  const alias = path.join(tmp, 'redirected data');
  fs.symlinkSync(root, alias, 'junction');
  const viaAlias = { NODE_ROUTE_ROOT: alias };
  const npmRun = run(path.join(bin, 'npm.exe'), ['run', '--silent', 'probe'], viaAlias);
  const line = npmRun.split(/\r?\n/).find(x => x.startsWith('ROUTE_PROBE '));
  assert.ok(line, npmRun);
  assertRoutedPath(JSON.parse(line.slice('ROUTE_PROBE '.length))[4], bundledScript);
  for (const name of ['npm', 'npx']) {
    const exe = path.join(bin, name + '.exe');
    assert.equal(run(exe, ['--version'], viaAlias), run(exe, ['--version']));
  }
  checkProbe('corepack', [], viaAlias, ['0', '0'], sdk22, bundledScript);
  assert.equal(fs.readFileSync(manifest, 'utf8'), manifestBytes);
  console.log('PASS: all CMD shims, per-entry Corepack resolution and offline real npm run inheritance');
} finally {
  fs.rmSync(tmp, { recursive: true, force: true });
}
