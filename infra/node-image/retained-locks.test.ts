// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { cp, mkdtemp, readFile, rename, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test, { type TestContext } from "node:test";
import { pinnedPackages, pinsOfLock, type PackageLock } from "./lock.ts";
import { MAIN_LOCK, RETAINED_LOCKS_MAX, lockFile, retainLock, retainedLocks } from "./retained-locks.ts";

const here = import.meta.dirname;
const conf = await readFile(join(here, "mkosi.conf"), "utf8");
const readLock = async (name: string, directory = here) =>
  JSON.parse(await readFile(lockFile(directory, name), "utf8")) as PackageLock;

/** An image definition of its own: the lock of main and nothing retained. */
async function definition(t: TestContext): Promise<string> {
  const directory = await mkdtemp(join(tmpdir(), "pgcf-locks-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  await cp(join(here, "packages.lock.json"), join(directory, "packages.lock.json"));
  return directory;
}
const change = async (directory: string, at: number) => {
  const lock = await readLock(MAIN_LOCK, directory);
  lock.packages[0]!.size = at;
  await writeFile(join(directory, "packages.lock.json"), `${JSON.stringify(lock, null, 2)}\n`);
};

test("the locks of this commit are named for their content, and mkosi.conf builds with each of them", async () => {
  const names = [MAIN_LOCK, ...(await retainedLocks(here))];
  for (const name of names) {
    const lock = await readLock(name);
    const locked = new Map([...lock.extra, ...lock.packages].map((entry) => [entry.name, entry.version]));
    const pins = pinnedPackages(pinsOfLock(conf, lock));
    assert.deepEqual([...pins.keys()], [...pinnedPackages(conf).keys()]);
    for (const [pinned, version] of pins) assert.equal(version, locked.get(pinned), `${name}: ${pinned}`);
  }
  // The lock of main needs no other definition, so its image is what it was before locks were retained.
  assert.equal(pinsOfLock(conf, await readLock(MAIN_LOCK)), conf);
  const line = execFileSync(process.execPath, [join(here, "retained-locks.ts"), "matrix"], { encoding: "utf8" });
  assert.equal(line, `package_locks=${JSON.stringify(names)}\n`);
});

test("a definition that needs a package the lock does not hold is refused", async () => {
  const lock = await readLock(MAIN_LOCK);
  assert.throws(() => pinsOfLock(`${conf}        new-package=1.0-1\n`, lock), /holds no new-package/);
});

test("a refresh keeps the lock it replaces, once", async (t) => {
  const directory = await definition(t);
  assert.deepEqual(await retainedLocks(directory), []);
  const before = await readFile(join(directory, "packages.lock.json"));
  const name = await retainLock(directory);
  await assert.rejects(retainedLocks(directory), /is packages\.lock\.json/);
  await change(directory, 1);
  assert.deepEqual(await retainedLocks(directory), [name]);
  assert.deepEqual(await readFile(lockFile(directory, name)), before);
});

test("a retained lock under another name, a malformed one and one too many are refused", async (t) => {
  const directory = await definition(t);
  const names = [];
  for (let at = 1; at <= RETAINED_LOCKS_MAX; at++) {
    names.push(await retainLock(directory));
    await change(directory, at);
  }
  assert.deepEqual(await retainedLocks(directory), [...names].sort());
  const extra = await retainLock(directory);
  await change(directory, 1000);
  await assert.rejects(retainedLocks(directory), /at most 4: remove the ones no node runs/);
  await rename(lockFile(directory, extra), lockFile(directory, "0".repeat(12)));
  await assert.rejects(retainedLocks(directory), /not named for its content/);
});
