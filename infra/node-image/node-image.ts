// SPDX-License-Identifier: Apache-2.0
// Node image driver. Usage (from the repository root):
//   node infra/node-image/node-image.ts resolve [--work DIR]
//   node infra/node-image/node-image.ts fetch   [--work DIR]
//   node infra/node-image/node-image.ts build   --binaries DIR [--work DIR] [--release NAME] [--lock NAME]
//   node infra/node-image/node-image.ts advisories [--work DIR]
//   node infra/node-image/node-image.ts refresh [--work DIR]
// --lock names a lock of retained-locks/ to build with instead of packages.lock.json (retained-locks.ts).
// The work directory defaults to .local/node-image; with Docker in a VM it must be a path the VM
// shares (Colima and Docker Desktop share the home directory).
import { spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdir, readFile, readdir, rm, stat, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { hostFilesSha256 } from "../../packages/contracts/src/releases.ts";
import { digestBinaries } from "./binaries.ts";
import { builderTag, withBuilderContext } from "./builder-bootstrap.ts";
import { readHostFiles } from "./host-files.ts";
import { download, sha256File } from "./download.ts";
import {
  aptListName,
  behindLock,
  compareDebianVersions,
  compareInstalled,
  debFileName,
  debianRepositories,
  installedFromManifest,
  liveRepositories,
  lockPackages,
  parsePackagesIndex,
  pinnedPackages,
  pinsOfLock,
  raisePins,
  releasedExtra,
  snapshotEpoch,
  validateLock,
  type LockedPackage,
  type PackageLock,
  type UpstreamRelease,
} from "./lock.ts";
import { MAIN_LOCK, lockFile, retainLock, retainedLocks } from "./retained-locks.ts";

const here = resolve(import.meta.dirname);
const lockPath = join(here, "packages.lock.json");
const confPath = join(here, "mkosi.conf");
const releasePattern = /^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$/;

function option(name: string, fallback?: string): string | undefined {
  const index = process.argv.indexOf(`--${name}`);
  if (index === -1) return fallback;
  const value = process.argv[index + 1];
  if (!value) throw new Error(`--${name} needs a value`);
  return value;
}

function run(command: string, args: string[], options: { quiet?: boolean } = {}): void {
  const result = spawnSync(command, args, { stdio: options.quiet ? "pipe" : "inherit" });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    throw new Error(`${command} ${args[0] ?? ""} exited with ${result.status ?? result.signal}`);
  }
}

// resolve replaces the package list, so an old one that validateLock now refuses (a pre-release,
// say) must not stop the run that fixes it.
async function readLock(options: { resolving?: boolean; path?: string } = {}): Promise<PackageLock> {
  const lock = JSON.parse(await readFile(options.path ?? lockPath, "utf8")) as PackageLock;
  validateLock(options.resolving ? { ...lock, packages: [] } : lock);
  const keySha = await sha256File(join(here, lock.pgdg.key.path));
  if (keySha !== lock.pgdg.key.sha256) throw new Error("the PGDG key does not match its locked sha256");
  return lock;
}

async function downloadAll(entries: LockedPackage[], directory: string): Promise<void> {
  await mkdir(directory, { recursive: true });
  const wanted = new Set(entries.map(debFileName));
  for (const name of await readdir(directory)) {
    if (!wanted.has(name)) await rm(join(directory, name), { recursive: true, force: true });
  }
  const queue = [...entries];
  const workers = Array.from({ length: 6 }, async () => {
    for (let entry = queue.shift(); entry; entry = queue.shift()) await download(entry, directory);
  });
  await Promise.all(workers);
}

async function buildBuilder(lock: PackageLock, work: string): Promise<string> {
  const tag = builderTag(lock);
  await withBuilderContext(lock, join(here, "builder"), work, download, (context, ca) => {
    run("docker", [
      "build",
      "--build-arg", `PGCF_BUILDER_BASE=${lock.builder.base}`,
      "--build-arg", `PGCF_DEBIAN_SNAPSHOT=${lock.debian.snapshot}`,
      "--build-arg", `PGCF_MKOSI_REPOSITORY=${lock.builder.mkosi.repository}`,
      "--build-arg", `PGCF_MKOSI_COMMIT=${lock.builder.mkosi.commit}`,
      "--build-arg", `PGCF_CA_CERTIFICATES_SHA256=${ca.sha256}`,
      "--tag", tag,
      context,
    ]);
  });
  return tag;
}

function runBuilder(
  tag: string,
  lock: PackageLock,
  mode: "resolve" | "build" | "advisories",
  mounts: { debs?: string; out: string; binaries?: string; conf?: string },
  release: string,
): void {
  run("docker", [
    "run", "--rm",
    // mkosi's sandbox needs it; the advisories only run apt.
    ...(mode === "advisories" ? [] : ["--privileged"]),
    "--volume", `${here}:/src:ro`,
    ...(mounts.conf ? ["--volume", `${mounts.conf}:/src/mkosi.conf:ro`] : []),
    ...(mounts.debs ? ["--volume", `${mounts.debs}:/debs:ro`] : []),
    ...(mounts.binaries ? ["--volume", `${mounts.binaries}:/binaries:ro`] : []),
    "--volume", `${mounts.out}:/out`,
    "--env", `PGCF_DEBIAN_SNAPSHOT=${lock.debian.snapshot}`,
    "--env", `PGCF_SOURCE_DATE_EPOCH=${snapshotEpoch(lock.debian.snapshot)}`,
    "--env", `PGCF_RELEASE=${release}`,
    "--env", `PGCF_PGDG_URL=${lock.pgdg.url}`,
    "--env", `PGCF_PGDG_SUITE=${lock.pgdg.suite}`,
    "--env", `PGCF_PGDG_FINGERPRINT=${lock.pgdg.key.fingerprint}`,
    tag, mode,
  ]);
}

async function resolveLock(work: string): Promise<void> {
  const lock = await readLock({ resolving: true });
  const extraDebs = join(work, "extra-debs");
  const out = join(work, "resolve");
  await downloadAll(lock.extra, extraDebs);
  await rm(out, { recursive: true, force: true });
  await mkdir(out, { recursive: true });
  const tag = await buildBuilder(lock, work);
  runBuilder(tag, lock, "resolve", { debs: extraDebs, out }, "resolve");

  const installed = installedFromManifest(JSON.parse(await readFile(join(out, "manifest.json"), "utf8")));
  const listNames = new Set(await readdir(join(out, "lists")));
  const indexes = [];
  for (const repository of debianRepositories(lock)) {
    const name = aptListName(repository);
    if (!listNames.has(name)) throw new Error(`missing signed index ${name}`);
    indexes.push({ repository, records: parsePackagesIndex(await readFile(join(out, "lists", name), "utf8")) });
  }
  const packages = lockPackages(installed, indexes, lock.extra);

  // apt verified every download against the signed indexes; check that the lock says the same.
  const downloaded = new Map<string, string>();
  for (const line of (await readFile(join(out, "downloaded.sha256"), "utf8")).split("\n")) {
    const [sha, path] = line.trim().split(/\s+/);
    if (sha && path) downloaded.set(path.split("/").pop()!, sha);
  }
  for (const entry of packages) {
    const sha = downloaded.get(entry.url.split("/").pop()!) ?? downloaded.get(debFileName(entry));
    if (sha && sha !== entry.sha256) throw new Error(`${entry.name}: downloaded file differs from its index`);
  }

  const updated: PackageLock = { ...lock, packages };
  validateLock(updated);
  await writeFile(lockPath, `${JSON.stringify(updated, null, 2)}\n`);
  console.log(`locked ${packages.length} packages at snapshot ${lock.debian.snapshot}`);
}

async function getJson(url: string, headers: Record<string, string> = {}): Promise<unknown> {
  const response = await fetch(url, { headers, signal: AbortSignal.timeout(60_000) });
  if (!response.ok) throw new Error(`${url} answered ${response.status}`);
  return response.json();
}

// An `extra` package at its project's latest GitHub release. GITHUB_TOKEN only raises the rate limit.
async function latestExtra(entry: LockedPackage): Promise<LockedPackage> {
  const project = /^https:\/\/github\.com\/([\w.-]+\/[\w.-]+)\/releases\/download\//.exec(entry.url)?.[1];
  if (!project) throw new Error(`${entry.name} does not come from a GitHub release`);
  const token = process.env.GITHUB_TOKEN;
  const release = await getJson(
    `https://api.github.com/repos/${project}/releases/latest`,
    token ? { authorization: `Bearer ${token}` } : {},
  );
  const latest = releasedExtra(entry, release as UpstreamRelease);
  return compareDebianVersions(latest.version, entry.version) > 0 ? latest : entry;
}

interface Newer {
  name: string;
  version: string;
  source: string;
}

// The locked packages that today's trixie-security, trixie-updates and PGDG indexes, or their
// project's GitHub releases, have at a newer version; a package pinned in mkosi.conf counts in an
// index only within its major series.
async function newerPackages(work: string, lock: PackageLock): Promise<{ newer: Newer[]; extra: LockedPackage[] }> {
  const out = join(work, "advisories");
  await rm(out, { recursive: true, force: true });
  await mkdir(out, { recursive: true });
  runBuilder(await buildBuilder(lock, work), lock, "advisories", { out }, "advisories");

  const pinned = pinnedPackages(await readFile(confPath, "utf8"));
  const newer: Newer[] = [];
  for (const repository of liveRepositories()) {
    const name = aptListName(repository);
    if (!existsSync(join(out, "lists", name))) throw new Error(`missing signed index ${name}`);
    const records = parsePackagesIndex(await readFile(join(out, "lists", name), "utf8"));
    for (const record of behindLock(lock, records, pinned)) {
      newer.push({ name: record.name, version: record.version, source: repository.suite });
    }
  }
  const extra = await Promise.all(lock.extra.map(latestExtra));
  for (const [index, entry] of extra.entries()) {
    if (entry !== lock.extra[index]) newer.push({ name: entry.name, version: entry.version, source: "github" });
  }

  const locked = new Map([...lock.extra, ...lock.packages].map((entry) => [entry.name, entry.version]));
  for (const { name, version, source } of newer) console.log(`${name} ${locked.get(name)} ${version} ${source}`);
  if (newer.length === 0) console.log("the lock is current");
  return { newer, extra };
}

// One "name locked available source" line for each newer package; the run fails if there is any.
async function checkAdvisories(work: string): Promise<void> {
  const { newer } = await newerPackages(work, await readLock());
  if (newer.length === 0) return;
  console.error(`${newer.length} locked packages have a newer version: run refresh`);
  process.exitCode = 1;
}

// The newest state that snapshot.debian.org holds of either archive; it answers a time between two
// states of an archive with the earlier one.
async function newestSnapshot(): Promise<string> {
  const after = `${new Date(Date.now() - 7 * 86_400_000).toISOString().slice(0, 10).replaceAll("-", "")}T000000Z`;
  const states = await Promise.all(
    ["debian", "debian-security"].map(async (archive) => {
      const url = `https://snapshot.debian.org/mr/timestamp/?archive=${archive}&after=${after}`;
      const { result } = (await getJson(url)) as { result: Record<string, string[]> };
      return result[archive] ?? [];
    }),
  );
  const newest = states.flat().sort().at(-1);
  if (!newest) throw new Error(`snapshot.debian.org lists no state after ${after}`);
  return newest;
}

// Brings mkosi.conf and the lock up to today's archives if a locked package has a newer version, and
// changes nothing otherwise.
async function refreshLock(work: string): Promise<void> {
  const lock = await readLock();
  const { newer, extra } = await newerPackages(work, lock);
  if (newer.length === 0) return;
  // The nodes keep the packages of this lock until their maintenance cycle: CI goes on building with it.
  console.log(`retained ${await retainLock(here)}`);
  await writeFile(confPath, raisePins(await readFile(confPath, "utf8"), newer));
  const next: PackageLock = { ...lock, debian: { snapshot: await newestSnapshot() }, extra };
  await writeFile(lockPath, `${JSON.stringify(next, null, 2)}\n`);
  await resolveLock(work);
}

async function fetchLocked(work: string, path = lockPath): Promise<PackageLock> {
  const lock = await readLock({ path });
  if (lock.packages.length === 0) throw new Error("the lock lists no packages; run resolve first");
  await downloadAll(lock.packages, join(work, "debs"));
  console.log(`verified ${lock.packages.length} locked packages`);
  return lock;
}

async function buildImage(work: string, binaries: string, release: string, lockName: string): Promise<void> {
  if (!releasePattern.test(release)) throw new Error("invalid release name");
  if (lockName !== MAIN_LOCK && !(await retainedLocks(here)).includes(lockName)) {
    throw new Error(`${lockName} is no retained lock`);
  }
  const path = lockFile(here, lockName);
  // Before the download and the build: a missing binary fails now, and the summary pins these files.
  const binaryDigests = await digestBinaries(binaries);
  // The tree that goes into the image is also what a release lists as its host files: a file the
  // tables do not name stops the build here, and the summary pins the digest of the list.
  const { files: hostFiles } = await readHostFiles();
  const lock = await fetchLocked(work, path);
  const out = join(work, "out");
  await rm(out, { recursive: true, force: true });
  await mkdir(out, { recursive: true });
  const tag = await buildBuilder(lock, work);
  const mounts: Parameters<typeof runBuilder>[3] = { debs: join(work, "debs"), out, binaries };
  if (lockName !== MAIN_LOCK) {
    mounts.conf = join(work, "mkosi.conf");
    await writeFile(mounts.conf, pinsOfLock(await readFile(confPath, "utf8"), lock));
  }
  runBuilder(tag, lock, "build", mounts, release);

  const installed = installedFromManifest(JSON.parse(await readFile(join(out, "manifest.json"), "utf8")));
  const problems = compareInstalled(lock, installed);
  if (problems.length > 0) throw new Error(`image differs from the lock:\n${problems.join("\n")}`);

  // zstd, because the Contabo rescue system that installs the image has no xz (Stage 1). Its
  // output does not depend on the number of threads, so every builder writes the same bytes.
  const raw = join(out, "pgcf-node.raw");
  const zst = `${raw}.zst`;
  run("docker", [
    "run", "--rm", "--entrypoint", "zstd",
    "--volume", `${out}:/out`, tag, "--quiet", "-19", "-T0", "--keep", "--force", "/out/pgcf-node.raw",
  ]);
  const summary = {
    release,
    debian_snapshot: lock.debian.snapshot,
    lock_sha256: await sha256File(path),
    raw: { sha256: await sha256File(raw), size: (await stat(raw)).size },
    zst: { sha256: await sha256File(zst), size: (await stat(zst)).size },
    binaries: binaryDigests,
    host_files_sha256: await hostFilesSha256(hostFiles),
  };
  await writeFile(join(out, "pgcf-node.json"), `${JSON.stringify(summary, null, 2)}\n`);
  await writeFile(
    join(out, "SHA256SUMS"),
    `${summary.raw.sha256}  pgcf-node.raw\n${summary.zst.sha256}  pgcf-node.raw.zst\n`,
  );
  console.log(JSON.stringify(summary));
}

const command = process.argv[2];
const work = resolve(option("work", join(here, "..", "..", ".local", "node-image"))!);
await mkdir(work, { recursive: true });
switch (command) {
  case "resolve":
    await resolveLock(work);
    break;
  case "fetch":
    await fetchLocked(work);
    break;
  case "advisories":
    await checkAdvisories(work);
    break;
  case "refresh":
    await refreshLock(work);
    break;
  case "build": {
    const binaries = option("binaries");
    if (!binaries) throw new Error("--binaries DIR is required: the image bakes in the four binaries a release pins");
    await buildImage(work, resolve(binaries), option("release", "local")!, option("lock", MAIN_LOCK)!);
    break;
  }
  default:
    console.error("usage: node-image.ts resolve|fetch|advisories|refresh [--work DIR] | build --binaries DIR [--work DIR] [--release NAME] [--lock NAME]");
    process.exit(2);
}
