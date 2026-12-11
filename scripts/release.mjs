import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { appendFileSync, readFileSync, writeFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { checkPackage } from './check-package.mjs';

const repository = 'plusplusoneplusplus/devtunnel-manager';
const packageName = '@plusplusoneplusplus/devtunnel-manager';
const registry = 'https://registry.npmjs.org';

export function parseVersion(version) {
    const match = /^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-(alpha|beta|rc)\.(0|[1-9]\d*))?$/.exec(version);
    assert(match, `Invalid release version: ${version}; use x.y.z or x.y.z-(alpha|beta|rc).n`);
    return { numbers: match.slice(1, 4).map(BigInt), prerelease: Boolean(match[4]) };
}

export function validateRelease(tag, manifest, actualRepository) {
    assert.equal(actualRepository, repository, 'Publishing is restricted to the package repository');
    assert.equal(manifest.name, packageName, 'Unexpected package name');
    assert.equal(manifest.repository?.url, `https://github.com/${repository}.git`, 'Repository URL must match');
    assert.equal(manifest.publishConfig?.access, 'public', 'Package must publish publicly');
    assert.equal(manifest.publishConfig?.registry, registry, 'Package must publish to public npm');
    assert.equal(manifest.license, 'MIT', 'Preserve the package license');
    assert(!manifest.private, 'Package must not be private');
    const version = parseVersion(manifest.version);
    assert.equal(tag, `v${manifest.version}`, 'Release tag must exactly match package.json version');
    return version.prerelease ? 'next' : 'latest';
}

export function checkRegistry(manifest, artifact, metadata) {
    const version = parseVersion(manifest.version);
    if (!version.prerelease && metadata?.['dist-tags']?.latest) {
        const latest = parseVersion(metadata['dist-tags'].latest);
        const difference = version.numbers.map((number, i) => number - latest.numbers[i]).find(number => number !== 0n);
        assert(difference === undefined || difference > 0n, 'Refusing to move latest backwards');
    }
    const existing = metadata?.versions?.[manifest.version];
    if (existing) {
        assert.equal(existing.dist?.integrity, artifact.integrity, 'Existing npm version has different archive bytes');
    }
    return Boolean(existing);
}

export function verifyArtifact(manifest, artifact, bytes, sha) {
    assert.equal(artifact.name, manifest.name, 'Artifact package name must match');
    assert.equal(artifact.version, manifest.version, 'Artifact version must match');
    assert.match(artifact.filename, /^[a-zA-Z0-9_.-]+\.tgz$/, 'Invalid archive filename');
    assert.equal(artifact.sha, sha, 'Artifact must come from the validated release commit');
    assert.equal(artifact.integrity, `sha512-${createHash('sha512').update(bytes).digest('base64')}`,
        'Artifact archive integrity mismatch');
}

function git(...args) {
    return execFileSync('git', args, { encoding: 'utf8' }).trim();
}

function output(values) {
    for (const [key, value] of Object.entries(values)) {
        console.log(`${key}=${value}`);
        if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `${key}=${value}\n`);
    }
}

export async function readRegistry(fetchRegistry = fetch) {
    const response = await fetchRegistry(`${registry}/${encodeURIComponent(packageName)}`, {
        signal: AbortSignal.timeout(30_000),
    });
    if (response.status === 404) return null;
    assert(response.ok, `npm registry lookup failed: HTTP ${response.status}`);
    const metadata = await response.json();
    assert.equal(metadata.name, packageName, 'Unexpected registry package');
    assert(metadata.versions && metadata['dist-tags'], 'Incomplete registry metadata');
    return metadata;
}

async function main(command) {
    const manifest = JSON.parse(readFileSync('package.json', 'utf8'));
    if (command === 'preflight') {
        const tag = process.env.RELEASE_TAG;
        assert(typeof tag === 'string' && tag.startsWith('v'), 'A release tag is required');
        parseVersion(tag.slice(1));
        const sha = git('rev-parse', '--verify', `refs/tags/${tag}^{commit}`);
        if (process.env.RELEASE_SHA) assert.equal(sha, process.env.RELEASE_SHA, 'Release tag moved during validation');
        execFileSync('git', ['merge-base', '--is-ancestor', sha, 'origin/main']);
        const taggedManifest = JSON.parse(git('show', `${sha}:package.json`));
        const distTag = validateRelease(tag, taggedManifest, process.env.GITHUB_REPOSITORY);
        output({ sha, version: taggedManifest.version, dist_tag: distTag });
        return;
    }
    if (command === 'pack') {
        const npm = process.platform === 'win32' ? 'npm.cmd' : 'npm';
        const [artifact] = JSON.parse(execFileSync(npm, ['pack', '--json', '--ignore-scripts'], {
            encoding: 'utf8', shell: process.platform === 'win32',
        }));
        checkPackage(manifest, artifact);
        artifact.sha = git('rev-parse', 'HEAD');
        writeFileSync('package-artifact.json', `${JSON.stringify(artifact, null, 2)}\n`);
        console.log(`Packed ${artifact.filename} (${artifact.integrity})`);
        return;
    }
    assert(['check-registry', 'verify-registry'].includes(command), `Unknown release command: ${command}`);
    const distTag = validateRelease(`v${manifest.version}`, manifest, process.env.GITHUB_REPOSITORY);
    const artifact = JSON.parse(readFileSync('package-artifact.json', 'utf8'));
    assert.match(artifact.filename, /^[a-zA-Z0-9_.-]+\.tgz$/, 'Invalid archive filename');
    verifyArtifact(manifest, artifact, readFileSync(artifact.filename), process.env.RELEASE_SHA);
    if (command === 'check-registry') {
        const exists = checkRegistry(manifest, artifact, await readRegistry());
        output({ exists, filename: artifact.filename });
        return;
    }
    for (let attempt = 0; attempt < 6; attempt++) {
        const metadata = await readRegistry();
        const exists = checkRegistry(manifest, artifact, metadata);
        if (exists && metadata['dist-tags'][distTag] === manifest.version) {
            console.log(`Verified ${manifest.name}@${manifest.version} (${distTag}, ${artifact.integrity})`);
            return;
        }
        if (attempt < 5) await new Promise(resolve => setTimeout(resolve, 5_000));
    }
    assert.fail('Published version or dist-tag is not visible; inspect npm before retrying');
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    await main(process.argv[2]);
}
