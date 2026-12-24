// SPDX-License-Identifier: Apache-2.0
// The package lock: every .deb in the node image with its version, URL, size and sha256.

export interface LockedPackage {
  name: string;
  version: string;
  architecture: string;
  url: string;
  sha256: string;
  size: number;
}

export interface PackageLock {
  builder: {
    base: string;
    mkosi: { repository: string; tag: string; commit: string };
  };
  debian: { snapshot: string };
  pgdg: {
    url: string;
    suite: string;
    key: { path: string; sha256: string; fingerprint: string };
  };
  extra: LockedPackage[];
  packages: LockedPackage[];
}

export interface IndexRecord {
  name: string;
  version: string;
  architecture: string;
  filename: string;
  sha256: string;
  size: number;
}

export interface Repository {
  // Base URL that the index's Filename fields are relative to, without a trailing slash.
  base: string;
  suite: string;
}

export interface InstalledPackage {
  name: string;
  version: string;
  architecture: string;
}

const snapshotPattern = /^[0-9]{8}T[0-9]{6}Z$/;
const sha256Pattern = /^[0-9a-f]{64}$/;
const packageNamePattern = /^[a-z0-9][a-z0-9+.-]+$/;
const versionPattern = /^[A-Za-z0-9.+~:-]+$/;
const architecturePattern = /^(?:amd64|all)$/;
// Debian writes a pre-release as "<next>~rc1": it sorts below the release it precedes. apt takes the
// highest version, so the unpinned PGDG archive once handed the image libpq5 19~rc1.
const prereleasePattern = /~(?:alpha|beta|rc)\d*/i;

export function debianRepositories(lock: PackageLock): Repository[] {
  const snapshot = lock.debian.snapshot;
  const main = `https://snapshot.debian.org/archive/debian/${snapshot}`;
  return [
    {
      base: `https://snapshot.debian.org/archive/debian-security/${snapshot}`,
      suite: "trixie-security",
    },
    { base: main, suite: "trixie-updates" },
    { base: main, suite: "trixie" },
    { base: lock.pgdg.url.replace(/\/+$/, ""), suite: lock.pgdg.suite },
  ];
}

// The suites an image update draws from, as they are today rather than at the snapshot.
export function liveRepositories(): Repository[] {
  return [
    { base: "https://deb.debian.org/debian-security", suite: "trixie-security" },
    { base: "https://deb.debian.org/debian", suite: "trixie-updates" },
    { base: "https://apt.postgresql.org/pub/repos/apt", suite: "trixie-pgdg" },
  ];
}

// apt's URItoFileName: drop the scheme, quote reserved characters, turn "/" into "_".
export function aptListName(repository: Repository): string {
  const uri = `${repository.base}/dists/${repository.suite}/main/binary-amd64/Packages`;
  const withoutScheme = uri.replace(/^[a-z]+:\/\//, "");
  let quoted = "";
  for (const character of withoutScheme) {
    const code = character.codePointAt(0) ?? 0;
    if (code <= 0x20 || code >= 0x7f || '\\|{}[]<>"^~_=!@#$%^&*'.includes(character)) {
      quoted += `%${code.toString(16).padStart(2, "0")}`;
    } else {
      quoted += character;
    }
  }
  return quoted.replaceAll("/", "_");
}

export function parsePackagesIndex(text: string): IndexRecord[] {
  const records: IndexRecord[] = [];
  for (const stanza of text.split(/\n\s*\n/)) {
    if (stanza.trim() === "") continue;
    const fields = new Map<string, string>();
    for (const line of stanza.split("\n")) {
      if (line === "" || line.startsWith(" ") || line.startsWith("\t")) continue;
      const colon = line.indexOf(":");
      if (colon <= 0) throw new Error(`malformed index line: ${line.slice(0, 80)}`);
      fields.set(line.slice(0, colon), line.slice(colon + 1).trim());
    }
    const name = fields.get("Package");
    const version = fields.get("Version");
    const architecture = fields.get("Architecture");
    const filename = fields.get("Filename");
    const sha256 = fields.get("SHA256");
    const size = fields.get("Size");
    if (!name || !version || !architecture || !filename || !sha256 || !size) {
      throw new Error(`incomplete index stanza for ${name ?? "unknown package"}`);
    }
    records.push({
      name,
      version,
      architecture,
      filename,
      sha256,
      size: Number(size),
    });
  }
  return records;
}

// dpkg's comparison of one upstream or revision string (Debian Policy 5.6.12): runs of non-digits
// compare character by character ("~" before everything, even the end; letters before other
// characters), runs of digits compare as numbers.
function compareVersionPart(a: string, b: string): number {
  const isDigit = (character: string | undefined) => character !== undefined && character >= "0" && character <= "9";
  const order = (character: string | undefined) => {
    if (character === undefined || isDigit(character)) return 0;
    if (character === "~") return -1;
    const code = character.charCodeAt(0);
    return /[A-Za-z]/.test(character) ? code : code + 256;
  };
  let i = 0;
  let j = 0;
  while (i < a.length || j < b.length) {
    while ((i < a.length && !isDigit(a[i])) || (j < b.length && !isDigit(b[j]))) {
      const difference = order(a[i]) - order(b[j]);
      if (difference !== 0) return Math.sign(difference);
      i++;
      j++;
    }
    const startA = i;
    const startB = j;
    while (isDigit(a[i])) i++;
    while (isDigit(b[j])) j++;
    const digitsA = a.slice(startA, i).replace(/^0+/, "");
    const digitsB = b.slice(startB, j).replace(/^0+/, "");
    if (digitsA.length !== digitsB.length) return digitsA.length < digitsB.length ? -1 : 1;
    if (digitsA !== digitsB) return digitsA < digitsB ? -1 : 1;
  }
  return 0;
}

function splitVersion(version: string): { epoch: number; upstream: string; revision: string } {
  const colon = version.indexOf(":");
  const rest = colon === -1 ? version : version.slice(colon + 1);
  const hyphen = rest.lastIndexOf("-");
  return {
    epoch: colon === -1 ? 0 : Number(version.slice(0, colon)),
    upstream: hyphen === -1 ? rest : rest.slice(0, hyphen),
    revision: hyphen === -1 ? "" : rest.slice(hyphen + 1),
  };
}

// -1, 0 or 1 as `a` sorts before, with or after `b` in dpkg's version order.
export function compareDebianVersions(a: string, b: string): number {
  const left = splitVersion(a);
  const right = splitVersion(b);
  return (
    Math.sign(left.epoch - right.epoch) ||
    compareVersionPart(left.upstream, right.upstream) ||
    compareVersionPart(left.revision, right.revision)
  );
}

// The epoch and the leading number of the upstream version: "0:18" for 18.6-1.pgdg13+2 and 19~rc1-1.
function majorSeries(version: string): string {
  const { epoch, upstream } = splitVersion(version);
  return `${epoch}:${/^[0-9]*/.exec(upstream)![0]}`;
}

const pinPattern = /^([ \t]+)([a-z0-9][a-z0-9+.-]+)=(\S+)[ \t]*$/gm;

// The packages that mkosi.conf pins to an exact version, such as "        libpq5=18.6-1.pgdg13+2".
export function pinnedPackages(conf: string): Map<string, string> {
  return new Map([...conf.matchAll(pinPattern)].map((match) => [match[2]!, match[3]!]));
}

// mkosi.conf with every pin that `newer` lists at a higher version raised to the highest release.
// libpq5 follows the server it is built with: the live PGDG index lists it only for the newest
// PostgreSQL major.
export function raisePins(conf: string, newer: { name: string; version: string }[]): string {
  return conf.replace(pinPattern, (_line, indent: string, name: string, pinned: string) => {
    const listed = name === "libpq5" ? "postgresql-18" : name;
    let highest = pinned;
    for (const { name: other, version } of newer) {
      if (other !== listed || prereleasePattern.test(version)) continue;
      if (compareDebianVersions(version, highest) > 0) highest = version;
    }
    return `${indent}${name}=${highest}`;
  });
}

// mkosi.conf with every pin at the version `lock` holds, which is how the image of a retained lock is
// asked for: apart from the versions, the definition is the commit's own. A pinned package that the
// lock does not hold means that the commit needs a package the nodes on that lock do not have.
export function pinsOfLock(conf: string, lock: PackageLock): string {
  const locked = new Map([...lock.extra, ...lock.packages].map((entry) => [entry.name, entry.version]));
  return conf.replace(pinPattern, (_line, indent: string, name: string) => {
    const version = locked.get(name);
    if (version === undefined) throw new Error(`the lock holds no ${name}, which mkosi.conf pins`);
    return `${indent}${name}=${version}`;
  });
}

// What GitHub's API says of a release.
export interface UpstreamRelease {
  tag_name: string;
  assets: { name: string; size: number; digest: string | null; browser_download_url: string }[];
}

// A package from an upstream release instead of an archive, at the version of `release`: the asset
// with the same file name, by the digest GitHub computed when it was uploaded.
export function releasedExtra(entry: LockedPackage, release: UpstreamRelease): LockedPackage {
  const version = release.tag_name.replace(/^v/, "");
  const file = entry.url.split("/").pop()!.replace(entry.version, version);
  const asset = release.assets.find((candidate) => candidate.name === file);
  if (!asset?.digest?.startsWith("sha256:")) {
    throw new Error(`release ${release.tag_name} of ${entry.name} has no ${file} with a sha256 digest`);
  }
  return { ...entry, version, url: asset.browser_download_url, sha256: asset.digest.slice(7), size: asset.size };
}

// The records of an index that carry a locked package's name at a newer version. A pinned package
// is a deliberate choice of major version (libpq5 follows its server, and PGDG's main component
// moves libpq5 to the newest major on release), so only its own major series counts for it.
export function behindLock(
  lock: PackageLock,
  records: IndexRecord[],
  pinned: ReadonlyMap<string, string> = new Map(),
): IndexRecord[] {
  const locked = new Map([...lock.extra, ...lock.packages].map((entry) => [entry.name, entry.version]));
  return records.filter((record) => {
    const version = locked.get(record.name);
    if (version === undefined || compareDebianVersions(record.version, version) <= 0) return false;
    return !pinned.has(record.name) || majorSeries(record.version) === majorSeries(version);
  });
}

export function key(item: InstalledPackage): string {
  return `${item.name} ${item.version} ${item.architecture}`;
}

// Map every installed package to exactly one downloadable, checksummed file.
export function lockPackages(
  installed: InstalledPackage[],
  indexes: { repository: Repository; records: IndexRecord[] }[],
  extra: LockedPackage[],
): LockedPackage[] {
  const available = new Map<string, LockedPackage>();
  for (const { repository, records } of indexes) {
    for (const record of records) {
      const entry: LockedPackage = {
        name: record.name,
        version: record.version,
        architecture: record.architecture,
        url: `${repository.base}/${record.filename}`,
        sha256: record.sha256,
        size: record.size,
      };
      const existing = available.get(key(entry));
      if (existing && (existing.sha256 !== entry.sha256 || existing.size !== entry.size)) {
        throw new Error(`${key(entry)} differs between ${existing.url} and ${entry.url}`);
      }
      if (!existing) available.set(key(entry), entry);
    }
  }
  for (const entry of extra) available.set(key(entry), entry);

  const locked: LockedPackage[] = [];
  const missing: string[] = [];
  for (const item of installed) {
    const entry = available.get(key(item));
    if (entry) locked.push(entry);
    else missing.push(key(item));
  }
  if (missing.length > 0) {
    throw new Error(`no signed index lists: ${missing.join(", ")}`);
  }
  return locked.sort((a, b) => key(a).localeCompare(key(b)));
}

// The built image must hold exactly the locked set: nothing missing, nothing added, no other version.
export function compareInstalled(
  lock: PackageLock,
  installed: InstalledPackage[],
): string[] {
  const expected = new Set(lock.packages.map(key));
  const actual = new Set(installed.map(key));
  const problems: string[] = [];
  for (const item of expected) if (!actual.has(item)) problems.push(`missing ${item}`);
  for (const item of actual) if (!expected.has(item)) problems.push(`unlocked ${item}`);
  return problems.sort();
}

export function installedFromManifest(manifest: unknown): InstalledPackage[] {
  const packages = (manifest as { packages?: unknown }).packages;
  if (!Array.isArray(packages)) throw new Error("manifest has no package list");
  return packages.map((item: unknown) => {
    const { type, name, version, architecture } = item as Record<string, unknown>;
    if (type !== "deb" || typeof name !== "string" || typeof version !== "string" || typeof architecture !== "string") {
      throw new Error("manifest package entry is not a deb with name, version and architecture");
    }
    return { name, version, architecture };
  });
}

export function snapshotEpoch(snapshot: string): number {
  const match = /^([0-9]{4})([0-9]{2})([0-9]{2})T([0-9]{2})([0-9]{2})([0-9]{2})Z$/.exec(snapshot);
  if (!match) throw new Error(`invalid snapshot ${snapshot}`);
  const [, year, month, day, hour, minute, second] = match.map(Number) as number[];
  return Date.UTC(year!, month! - 1, day!, hour!, minute!, second!) / 1000;
}

function checkPackage(entry: LockedPackage, where: string): void {
  if (!packageNamePattern.test(entry.name)) throw new Error(`${where}: invalid name ${entry.name}`);
  if (!versionPattern.test(entry.version)) throw new Error(`${where}: invalid version of ${entry.name}`);
  if (prereleasePattern.test(entry.version)) {
    throw new Error(`${where}: ${entry.name} ${entry.version} is a pre-release; pin the release in mkosi.conf`);
  }
  if (!architecturePattern.test(entry.architecture)) {
    throw new Error(`${where}: invalid architecture of ${entry.name}`);
  }
  if (!entry.url.startsWith("https://")) throw new Error(`${where}: ${entry.name} is not fetched over HTTPS`);
  if (!sha256Pattern.test(entry.sha256)) throw new Error(`${where}: invalid sha256 of ${entry.name}`);
  if (!Number.isSafeInteger(entry.size) || entry.size <= 0) {
    throw new Error(`${where}: invalid size of ${entry.name}`);
  }
}

export function validateLock(lock: PackageLock): void {
  if (!/@sha256:[0-9a-f]{64}$/.test(lock.builder.base)) throw new Error("builder base must be pinned by digest");
  if (!/^[0-9a-f]{40}$/.test(lock.builder.mkosi.commit)) throw new Error("mkosi must be pinned to a commit");
  if (!snapshotPattern.test(lock.debian.snapshot)) throw new Error("invalid Debian snapshot");
  if (!lock.pgdg.url.startsWith("https://")) throw new Error("PGDG must be fetched over HTTPS");
  if (!sha256Pattern.test(lock.pgdg.key.sha256)) throw new Error("invalid PGDG key sha256");
  for (const entry of lock.extra) checkPackage(entry, "extra");
  const seen = new Set<string>();
  for (const entry of lock.packages) {
    checkPackage(entry, "packages");
    if (seen.has(entry.name)) throw new Error(`package ${entry.name} is locked twice`);
    seen.add(entry.name);
  }
}

export function debFileName(entry: LockedPackage): string {
  return `${entry.name}_${entry.version.replaceAll(":", "%3a")}_${entry.architecture}.deb`;
}
