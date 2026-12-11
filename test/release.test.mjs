import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { test } from 'node:test';
import { checkRegistry, parseVersion, readRegistry, validateRelease, verifyArtifact } from '../scripts/release.mjs';

const repository = 'plusplusoneplusplus/devtunnel-manager';
const manifest = { ...JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8')), version: '0.1.0' };
const bytes = Buffer.from('validated tarball');
const artifact = {
    name: manifest.name, version: manifest.version, filename: 'devtunnel-manager-0.1.0.tgz',
    sha: 'abc123', integrity: `sha512-${createHash('sha512').update(bytes).digest('base64')}`,
};

test('release tags match package versions and select the correct dist-tag', () => {
    assert.equal(validateRelease('v0.1.0', manifest, repository), 'latest');
    for (const suffix of ['alpha.0', 'beta.1', 'rc.2']) {
        const version = `0.2.0-${suffix}`;
        assert.equal(validateRelease(`v${version}`, { ...manifest, version }, repository), 'next');
    }
    assert.throws(() => validateRelease('v0.2.0', manifest, repository), /exactly match/);
    for (const version of ['01.0.0', '0.1', '0.1.0-beta.01', '0.1.0+build', '0.1.0;echo bad', '../main']) {
        assert.throws(() => parseVersion(version), /Invalid release version/);
    }
});

test('release identity cannot publish from a fork, private package, or other registry', () => {
    assert.throws(() => validateRelease('v0.1.0', manifest, 'someone/devtunnel-manager'), /restricted/);
    for (const change of [
        { name: '@someone/devtunnel-manager' }, { private: true }, { license: 'UNLICENSED' },
        { repository: { url: 'https://github.com/someone/devtunnel-manager.git' } },
        { publishConfig: { access: 'restricted', registry: 'https://registry.npmjs.org' } },
        { publishConfig: { access: 'public', registry: 'https://npm.pkg.github.com' } },
    ]) {
        assert.throws(() => validateRelease('v0.1.0', { ...manifest, ...change }, repository));
    }
});

test('registry retries require matching bytes and stable releases cannot move latest backwards', () => {
    assert.equal(checkRegistry(manifest, artifact, null), false);
    assert.equal(checkRegistry(manifest, artifact, { 'dist-tags': { latest: '0.0.9' }, versions: {} }), false);
    const metadata = {
        'dist-tags': { latest: '0.1.0' },
        versions: { '0.1.0': { dist: { integrity: artifact.integrity } } },
    };
    assert.equal(checkRegistry(manifest, artifact, metadata), true);
    assert.throws(() => checkRegistry(manifest, { ...artifact, integrity: 'different' }, metadata), /different archive bytes/);
    for (const latest of ['0.1.1', '0.2.0', '1.0.0']) {
        assert.throws(() => checkRegistry(manifest, artifact, { 'dist-tags': { latest } }), /backwards/);
    }
    assert.equal(checkRegistry({ ...manifest, version: '0.2.0-beta.1' }, artifact, {
        'dist-tags': { latest: '1.0.0' }, versions: {},
    }), false);
});

test('archive verification rejects altered bytes, wrong commits, and unsafe paths', () => {
    verifyArtifact(manifest, artifact, bytes, 'abc123');
    assert.throws(() => verifyArtifact(manifest, artifact, Buffer.from('changed'), 'abc123'), /integrity mismatch/);
    assert.throws(() => verifyArtifact(manifest, artifact, bytes, 'other'), /validated release commit/);
    for (const filename of ['../archive.tgz', '/archive.tgz', '--help.tgz\nx', 'archive.zip']) {
        assert.throws(() => verifyArtifact(manifest, { ...artifact, filename }, bytes, 'abc123'), /filename/);
    }
    assert.throws(() => verifyArtifact(manifest, { ...artifact, version: '0.2.0' }, bytes, 'abc123'), /version/);
});

test('only HTTP 404 means a missing package; registry failures remain errors', async () => {
    assert.equal(await readRegistry(async () => ({ status: 404 })), null);
    await assert.rejects(readRegistry(async () => ({ status: 403, ok: false })), /HTTP 403/);
    await assert.rejects(readRegistry(async () => ({ status: 503, ok: false })), /HTTP 503/);
    await assert.rejects(readRegistry(async () => { throw new Error('network failed'); }), /network failed/);
    const metadata = { name: manifest.name, versions: {}, 'dist-tags': {} };
    assert.deepEqual(await readRegistry(async () => ({ ok: true, json: async () => metadata })), metadata);
    await assert.rejects(readRegistry(async () => ({ ok: true, json: async () => ({ name: 'wrong' }) })), /Unexpected registry package/);
});

test('preflight resolves a real tag, checks main ancestry, and detects moved tags', () => {
    const directory = mkdtempSync(join(tmpdir(), 'devtunnel-manager-release-test-'));
    const script = fileURLToPath(new URL('../scripts/release.mjs', import.meta.url));
    const git = (...args) => execFileSync('git', args, {
        cwd: directory, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
        env: { ...process.env, GIT_AUTHOR_NAME: 'Test', GIT_AUTHOR_EMAIL: 'test@example.invalid',
            GIT_COMMITTER_NAME: 'Test', GIT_COMMITTER_EMAIL: 'test@example.invalid' },
    }).trim();
    const preflight = (tag, sha) => execFileSync(process.execPath, [script, 'preflight'], {
        cwd: directory, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'],
        env: { ...process.env, GITHUB_OUTPUT: '', GITHUB_REPOSITORY: repository, RELEASE_TAG: tag, RELEASE_SHA: sha ?? '' },
    });
    try {
        git('init', '--initial-branch=main');
        writeFileSync(join(directory, 'package.json'), JSON.stringify(manifest));
        git('add', 'package.json');
        git('-c', 'commit.gpgsign=false', 'commit', '-m', 'fixture');
        const sha = git('rev-parse', 'HEAD');
        git('update-ref', 'refs/remotes/origin/main', sha);
        git('-c', 'tag.gpgsign=false', 'tag', 'v0.1.0');
        assert.match(preflight('v0.1.0'), new RegExp(`sha=${sha}`));
        assert.throws(() => preflight('v0.1.0', 'different'), /tag moved/);
        assert.throws(() => preflight('v0.2.0'));
        const orphan = git('commit-tree', 'HEAD^{tree}', '-m', 'not on main');
        git('-c', 'tag.gpgsign=false', 'tag', 'v0.2.0', orphan);
        assert.throws(() => preflight('v0.2.0'));
        git('-c', 'tag.gpgsign=false', 'tag', 'v0.3.0');
        assert.throws(() => preflight('v0.3.0'), /exactly match/);
    } finally {
        rmSync(directory, { recursive: true, force: true });
    }
});

test('publishing is gated by validation, uses the checked archive, and gives OIDC only to publishing', () => {
    const workflow = readFileSync(new URL('../.github/workflows/publish.yml', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
    const job = name => workflow.slice(workflow.indexOf(`\n  ${name}:`) + 1).split(/\n  [a-z]+:\n/)[0];
    assert.match(workflow, /^permissions:\n  contents: read$/m);
    assert.doesNotMatch(workflow, /^  pull_request:/m);
    assert.match(workflow, /publish:\n(?:.*\n)*?\s+default: false/);
    assert.match(workflow, /cancel-in-progress: false/);
    assert.match(job('validate'), /ref: \$\{\{ needs\.preflight\.outputs\.sha \}\}/);
    const publish = job('publish');
    assert.match(publish, /needs: \[preflight, validate\]/);
    assert.match(publish, /environment: npm/);
    assert.match(publish, /id-token: write/);
    assert.match(publish, /npm publish "\$ARCHIVE" --ignore-scripts --access public .*--tag "\$DIST_TAG"/);
    assert.match(publish, /if: steps\.registry\.outputs\.exists == 'false'/);
    assert.doesNotMatch(workflow, /NODE_AUTH_TOKEN|NPM_TOKEN|secrets\./);
    for (const name of ['preflight', 'validate']) assert.doesNotMatch(job(name), /id-token/);
    const ci = readFileSync(new URL('../.github/workflows/ci.yml', import.meta.url), 'utf8').replace(/\r\n/g, '\n');
    assert(ci.indexOf('npm run check:package') < ci.indexOf('npm run pack:release'));
    assert(ci.includes('npm run test:release'));
});
