/**
 * Saved tunnel preference.
 *
 * A small versioned JSON file (default `devtunnel.json`, see
 * {@link DevTunnelConfigStore.fileName}) under a caller-chosen data directory,
 * with three required fields (`tunnelId`, `enabled`, `version`) plus an optional
 * `publicUrl` cache. Writes are atomic (temp file + rename), so a crash
 * mid-write never leaves a half-written file.
 *
 *   - A missing file means hosting is off (`enabled: false`).
 *   - Start persists `enabled: true`, Stop persists `enabled: false`, Retry
 *     leaves it alone.
 *   - The default tunnel ID is `<computer-name>-<suffix>`.
 *   - Malformed content throws {@link DevTunnelConfigError} instead of being
 *     treated as "off", so the caller decides how to present it.
 *
 * All filesystem access flows through injectable seams so tests never touch disk.
 */

import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';
import { canonicalDevTunnelPublicUrl } from './host';

/** The on-disk schema version of the preference file. */
export const DEVTUNNEL_CONFIG_VERSION = 1;

/** The default preference file name under the caller's data dir. */
export const DEVTUNNEL_CONFIG_FILENAME = 'devtunnel.json';

/** The default tunnel-ID suffix: `<computer-name>-devtunnel`. */
export const DEVTUNNEL_DEFAULT_SUFFIX = 'devtunnel';

/** The persisted, machine-global DevTunnel exposure preference. */
export interface DevTunnelConfig {
    /** The stable DevTunnel ID to host (e.g. `<computer-name>-devtunnel`). */
    tunnelId: string;
    /** The feature gate — off by default; toggled by Start/Stop. */
    enabled: boolean;
    /** On-disk schema version, for future migrations. */
    version: number;
    /**
     * The persistent tunnel's public URL as last reported by the Dev Tunnels
     * service, in canonical `https://<code>-<port>.<cluster>.devtunnels.ms` form.
     * Dev Tunnels never derives the URL from the tunnel ID — the `<code>` label
     * is service-assigned — but it is stable for the life of the tunnel, so it is
     * cached here and offered by Copy Public URL even while the host is starting
     * or offline. Absent until the URL is first observed; cleared when the tunnel
     * ID changes. (Replaces the older `cluster`-only cache, which is ignored.)
     */
    publicUrl?: string;
}

/**
 * A malformed or unreadable preference file. Distinct from a *missing*
 * file (which is a valid "feature off" state), so callers can present a corrupt
 * config as an error rather than silently defaulting to off.
 */
export class DevTunnelConfigError extends Error {
    constructor(message: string) {
        super(message);
        this.name = 'DevTunnelConfigError';
    }
}

/** Injectable filesystem seams so the store is testable without touching disk. */
export interface DevTunnelConfigStore {
    readText?: (filePath: string) => string;
    writeText?: (filePath: string, data: string) => void;
    rename?: (from: string, to: string) => void;
    ensureDir?: (dir: string) => void;
    /**
     * The tunnel-ID suffix to use when generating a first-run (ENOENT) or
     * corrupt-file fallback config. Defaults to {@link DEVTUNNEL_DEFAULT_SUFFIX}.
     * Give each app its own suffix so two apps on one machine never claim the
     * same default tunnel.
     */
    defaultSuffix?: string;
    /** The preference file name. Defaults to {@link DEVTUNNEL_CONFIG_FILENAME}. */
    fileName?: string;
}

function configFileName(store: DevTunnelConfigStore): string {
    return store.fileName || DEVTUNNEL_CONFIG_FILENAME;
}

function configPath(dataDir: string, store: DevTunnelConfigStore): string {
    return path.join(dataDir, configFileName(store));
}

/**
 * Derive the default tunnel ID `<computer-name>-<suffix>` from a machine name.
 *
 * The name is reduced to the leading host label (dropping any DNS domain),
 * lowercased, and stripped down to the `[a-z0-9-]` characters a DevTunnel ID
 * allows, so it stays safe for the arbitrary values `os.hostname()` can return.
 * Give each app its own `suffix` so two apps never contend for one tunnel.
 */
export function defaultTunnelId(
    computerName: string = os.hostname(),
    suffix: string = DEVTUNNEL_DEFAULT_SUFFIX,
): string {
    const base = (computerName || '')
        .split('.')[0]
        .trim()
        .toLowerCase()
        .replace(/[^a-z0-9-]+/g, '-')
        .replace(/^-+|-+$/g, '');
    const safeSuffix = (suffix || DEVTUNNEL_DEFAULT_SUFFIX)
        .trim()
        .toLowerCase()
        .replace(/[^a-z0-9-]+/g, '-')
        .replace(/^-+|-+$/g, '') || DEVTUNNEL_DEFAULT_SUFFIX;
    return `${base || 'host'}-${safeSuffix}`;
}

/** The default, feature-off config for a machine with no saved preference. */
export function defaultDevTunnelConfig(
    computerName?: string,
    suffix?: string,
): DevTunnelConfig {
    return {
        tunnelId: defaultTunnelId(computerName, suffix),
        enabled: false,
        version: DEVTUNNEL_CONFIG_VERSION,
    };
}

/**
 * Validate and normalize an arbitrary parsed value into a {@link DevTunnelConfig}.
 * Throws {@link DevTunnelConfigError} when a required field is missing or has the
 * wrong type, so a truncated or hand-edited file is rejected rather than partly
 * honored.
 */
export function parseDevTunnelConfig(raw: unknown): DevTunnelConfig {
    if (!raw || typeof raw !== 'object') {
        throw new DevTunnelConfigError('Dev tunnel config is not a JSON object');
    }
    const obj = raw as Record<string, unknown>;
    if (typeof obj.tunnelId !== 'string' || obj.tunnelId.trim() === '') {
        throw new DevTunnelConfigError('Dev tunnel config is missing a valid "tunnelId"');
    }
    if (typeof obj.enabled !== 'boolean') {
        throw new DevTunnelConfigError('Dev tunnel config is missing a valid "enabled" flag');
    }
    if (typeof obj.version !== 'number' || !Number.isInteger(obj.version) || obj.version < 1) {
        throw new DevTunnelConfigError('Dev tunnel config has an invalid "version"');
    }
    const config: DevTunnelConfig = {
        tunnelId: obj.tunnelId.trim(),
        enabled: obj.enabled,
        version: obj.version,
    };
    // The public URL is a derived cache, not user intent: a missing or malformed
    // value is dropped rather than rejected, so it can never wedge the file.
    const publicUrl = typeof obj.publicUrl === 'string' ? canonicalDevTunnelPublicUrl(obj.publicUrl) : undefined;
    if (publicUrl) {
        config.publicUrl = publicUrl;
    }
    return config;
}

/**
 * Read the persisted preference.
 *
 *   - A *missing* file resolves to the default, feature-off config — this is the
 *     normal "never configured" state, not an error.
 *   - A file that exists but is unreadable, not valid JSON, or missing/mistyped
 *     fields throws {@link DevTunnelConfigError}.
 */
export function readDevTunnelConfig(
    dataDir: string,
    store: DevTunnelConfigStore = {},
): DevTunnelConfig {
    const readText = store.readText ?? ((p) => fs.readFileSync(p, 'utf8'));
    let text: string;
    try {
        text = readText(configPath(dataDir, store));
    } catch (err) {
        if ((err as NodeJS.ErrnoException).code === 'ENOENT') {
            return defaultDevTunnelConfig(undefined, store.defaultSuffix);
        }
        throw new DevTunnelConfigError(
            `Failed to read ${configFileName(store)}: ${(err as Error).message}`,
        );
    }
    let parsed: unknown;
    try {
        parsed = JSON.parse(text);
    } catch {
        throw new DevTunnelConfigError(`${configFileName(store)} contains invalid JSON`);
    }
    return parseDevTunnelConfig(parsed);
}

/**
 * Lenient read used by the setters below: returns the current config, or the
 * default when the file is missing OR corrupt. A corrupt file must never wedge
 * Start/Stop/Configure — writing a fresh valid config recovers from it.
 */
function currentOrDefault(dataDir: string, store: DevTunnelConfigStore): DevTunnelConfig {
    try {
        return readDevTunnelConfig(dataDir, store);
    } catch {
        return defaultDevTunnelConfig(undefined, store.defaultSuffix);
    }
}

/**
 * Persist `config` atomically: write a sibling `*.tmp` then rename it over the
 * target, so a reader never observes a partially written file. The config is
 * validated first, so an invalid value is rejected before any file is touched.
 */
export function writeDevTunnelConfig(
    dataDir: string,
    config: DevTunnelConfig,
    store: DevTunnelConfigStore = {},
): void {
    const normalized = parseDevTunnelConfig(config);
    const ensureDir = store.ensureDir ?? ((d) => { fs.mkdirSync(d, { recursive: true }); });
    const writeText = store.writeText ?? ((p, data) => fs.writeFileSync(p, data));
    const rename = store.rename ?? ((from, to) => fs.renameSync(from, to));
    ensureDir(dataDir);
    const finalPath = configPath(dataDir, store);
    const tmpPath = `${finalPath}.tmp`;
    writeText(tmpPath, `${JSON.stringify(normalized, null, 2)}\n`);
    rename(tmpPath, finalPath);
}

/**
 * Persist the enabled flag (Start → `true`, Stop → `false`) while keeping the
 * current tunnel ID. Returns the persisted config.
 */
export function setDevTunnelEnabled(
    dataDir: string,
    enabled: boolean,
    store: DevTunnelConfigStore = {},
): DevTunnelConfig {
    const next: DevTunnelConfig = {
        ...currentOrDefault(dataDir, store),
        enabled,
        version: DEVTUNNEL_CONFIG_VERSION,
    };
    writeDevTunnelConfig(dataDir, next, store);
    return next;
}

/**
 * Persist a new tunnel ID (from the Configure… modal Save) while preserving the
 * current enabled flag. Returns the persisted config. Throws when the ID is
 * blank.
 */
export function setDevTunnelId(
    dataDir: string,
    tunnelId: string,
    store: DevTunnelConfigStore = {},
): DevTunnelConfig {
    const trimmed = tunnelId.trim();
    if (!trimmed) {
        throw new DevTunnelConfigError('Tunnel ID cannot be empty');
    }
    const current = currentOrDefault(dataDir, store);
    const next: DevTunnelConfig = {
        ...current,
        tunnelId: trimmed,
        version: DEVTUNNEL_CONFIG_VERSION,
    };
    // A different tunnel has a different service-assigned URL, so the cached
    // one stops being trustworthy the moment the ID changes.
    if (trimmed !== current.tunnelId) {
        delete next.publicUrl;
    }
    writeDevTunnelConfig(dataDir, next, store);
    return next;
}

/**
 * Cache the public URL the tunnel reported, preserving the tunnel ID and enabled
 * flag. The URL is stored in canonical `<code>-<port>` form. Returns the
 * persisted config. A URL that is not a Dev Tunnels web-forwarding URL is
 * rejected before anything is written, so a bad parse never corrupts the file.
 */
export function setDevTunnelPublicUrl(
    dataDir: string,
    publicUrl: string,
    store: DevTunnelConfigStore = {},
): DevTunnelConfig {
    const normalized = canonicalDevTunnelPublicUrl(publicUrl ?? '');
    if (!normalized) {
        throw new DevTunnelConfigError(`Invalid dev tunnel public URL "${publicUrl}"`);
    }
    const next: DevTunnelConfig = {
        ...currentOrDefault(dataDir, store),
        publicUrl: normalized,
        version: DEVTUNNEL_CONFIG_VERSION,
    };
    writeDevTunnelConfig(dataDir, next, store);
    return next;
}
