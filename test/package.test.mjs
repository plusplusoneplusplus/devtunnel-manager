import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { checkPackage } from '../scripts/check-package.mjs';

const manifest = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
const files = ['package.json', 'LICENSE', 'README.md', 'dist/index.js', 'dist/index.d.ts', 'dist/host.js'];
const archive = { name: manifest.name, version: manifest.version, files: files.map(path => ({ path })) };

test('package checks require entry points and documentation', () => {
    checkPackage(manifest, archive);
    for (const missing of ['package.json', 'LICENSE', 'README.md', 'dist/index.js', 'dist/index.d.ts']) {
        assert.throws(() => checkPackage(manifest, { ...archive, files: archive.files.filter(file => file.path !== missing) }));
    }
    assert.throws(() => checkPackage(manifest, { ...archive, version: '9.9.9' }), /version must match/);
});

test('package checks exclude sources, tests, sidecar, and source maps', () => {
    for (const path of ['src/index.ts', 'test/cli.test.ts', 'sidecar/Cargo.toml', 'scripts/release.mjs',
        'node_modules/x/index.js', 'dist/index.js.map', 'dist/cli.test.js']) {
        assert.throws(() => checkPackage(manifest, { ...archive, files: [...archive.files, { path }] }));
    }
});

test('runtime dependencies must resolve from npm', () => {
    for (const field of ['dependencies', 'optionalDependencies', 'peerDependencies']) {
        for (const spec of ['file:../x', 'workspace:*', '../x', 'github:owner/x', 'owner/x', 'https://example.invalid/x.tgz']) {
            assert.throws(() => checkPackage({ ...manifest, [field]: { x: spec } }, archive), /must resolve from npm/);
        }
    }
    checkPackage({ ...manifest, devDependencies: { x: 'file:../x' } }, archive);
});

test('the published manifest is public, app-neutral, and dependency-free', () => {
    assert.equal(manifest.name, '@plusplusoneplusplus/devtunnel-manager');
    assert.equal(manifest.private, undefined);
    assert.deepEqual(manifest.publishConfig, { access: 'public', registry: 'https://registry.npmjs.org' });
    assert.deepEqual(manifest.files, ['dist']);
    assert.equal(manifest.dependencies, undefined);
});
