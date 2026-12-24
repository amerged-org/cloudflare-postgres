// SPDX-License-Identifier: Apache-2.0
// The step of CI's job `sign-release` (ULTRA plan 9.3, docs/operations/release-signing.md):
//
//   node scripts/operations/sign-release.ts sign --image-dir DIR --binaries DIR [--lock FILE]
//   node scripts/operations/sign-release.ts sign-commit --commit SHA --locks JSON --artifacts DIR --out DIR
//
// `sign-commit` signs every release of a commit: `--locks` is the workflow's list of package locks
// (infra/node-image/retained-locks.ts), `--artifacts` holds one directory for each artifact of the
// job `node-image`. A list that is not the checkout's, a lock without a build, a build whose lock is
// not byte for byte the checkout's or that bears another name, or builds whose software differs fail
// before anything is signed. The signatures go to DIR/release.sig and, for a
// retained lock, DIR/os-<lock>/release.sig.
//
// `sign` takes the release's manifest (the digests the registration states, `ReleaseManifestFields`:
// the image's compressed and raw sha256 and size from the build summary `pgcf-node.json`, the four
// binaries, the package lock, the snapshot and the host files) and has the signer Worker
// (`apps/release-signer`) sign it. The job holds no key and no secret:
// it proves who it is to the signer with the identity token of its own GitHub Actions run, which
// the runner hands to a job that has `id-token: write`, requested here for the signer's address
// as its audience. The signature is written to DIR/release.sig, which the registration reads and
// the API verifies and stores. The options are those of register-node-image.ts, and the files are checked the
// same way. The signer's address is the variable RELEASE_SIGNER_URL (the repository variable of
// that name, an origin). The step fails, and writes nothing, while the committed public key is
// still the placeholder, while the signer cannot be reached, and when it answers with anything
// but a signature. Neither token is ever printed.
import { createHash } from "node:crypto";
import { chmod, mkdir, readFile, readdir, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { parseArgs } from "node:util";
import {
  MAIN_LOCK,
  lockFile,
  retainedLocks,
} from "../../infra/node-image/retained-locks.ts";
import {
  RELEASE_SIGNATURE_FILE,
  RELEASE_SIGN_PATH,
  ReleaseSignature,
  commitReleaseId,
  releaseManifestFields,
  type ReleaseManifestFields,
} from "../../packages/contracts/src/releases.ts";
import { releaseManifest, type Manifest } from "./register-node-image.ts";
import {
  PLACEHOLDER_RELEASE_KEY,
  RELEASE_KEY_FILE,
  readReleaseKey,
} from "./release-signing.ts";

type Fetch = (url: string, init?: RequestInit) => Promise<Response>;
type Environment = Record<string, string | undefined>;
/** The image definition of this checkout. */
const IMAGE_DEFINITION = resolve(import.meta.dirname, "../../infra/node-image");

/** The signer's origin, which is also the audience of the identity token: https, or http on this machine. */
function signerOrigin(environment: Environment): string {
  const url = URL.parse(environment.RELEASE_SIGNER_URL ?? "");
  const loopback = ["127.0.0.1", "localhost", "[::1]"].includes(
    url?.hostname ?? "",
  );
  if (!environment.RELEASE_SIGNER_URL)
    throw new Error(
      "RELEASE_SIGNER_URL is not set: it is the repository variable that holds the signer Worker's https origin (docs/operations/release-signing.md)",
    );
  if (
    !url ||
    (url.protocol !== "https:" && !(url.protocol === "http:" && loopback)) ||
    url.username !== "" ||
    url.password !== "" ||
    url.pathname !== "/" ||
    url.search !== "" ||
    url.hash !== ""
  )
    throw new Error(
      "RELEASE_SIGNER_URL must be an https origin and nothing more: a scheme, a host and no path, query or credentials",
    );
  return url.origin;
}

/** The identity token of this run, for the signer as its audience. */
async function identityToken(
  environment: Environment,
  audience: string,
  fetchImpl: Fetch,
): Promise<string> {
  const requestUrl = URL.parse(environment.ACTIONS_ID_TOKEN_REQUEST_URL ?? "");
  const credential = environment.ACTIONS_ID_TOKEN_REQUEST_TOKEN;
  if (!requestUrl || !credential)
    throw new Error(
      "no identity token can be requested: the job needs `permissions: id-token: write`, which is what gives a step ACTIONS_ID_TOKEN_REQUEST_URL and ACTIONS_ID_TOKEN_REQUEST_TOKEN",
    );
  requestUrl.searchParams.set("audience", audience);
  let value: unknown;
  try {
    const response = await fetchImpl(requestUrl.href, {
      headers: {
        authorization: `bearer ${credential}`,
        accept: "application/json; api-version=2.0",
      },
      redirect: "error",
      signal: AbortSignal.timeout(30_000),
    });
    if (!response.ok) throw new Error("status");
    value = ((await response.json()) as { value?: unknown }).value;
  } catch {
    throw new Error("the runner did not give an identity token for this job");
  }
  if (typeof value !== "string" || !/^[A-Za-z0-9_.-]{20,8000}$/.test(value))
    throw new Error("the runner did not give an identity token for this job");
  return value;
}

/** The facts of the manifest that the registration states, which are what the signer signs. */
export const signedFields = (manifest: Manifest): ReleaseManifestFields =>
  releaseManifestFields({ id: manifest.version, ...manifest.registration });

/**
 * Has the signer sign the manifest of a build and writes the signature, 128 hex digits and a line
 * feed, as `release.sig` into `directory`. Nothing is written for a build that cannot be signed,
 * and while `committedKey`, the public key of this checkout that the build's agent trusts, is
 * still the placeholder, nobody is asked: the signer's key would sign a build whose agents trust
 * a key that nobody holds.
 */
export async function signBuild(
  manifest: Manifest,
  directory: string,
  options: {
    environment: Environment;
    committedKey: string;
    fetchImpl?: Fetch;
  },
): Promise<string> {
  const fetchImpl = options.fetchImpl ?? fetch;
  if (options.committedKey === PLACEHOLDER_RELEASE_KEY)
    throw new Error(
      "apps/node-agent/release-signing.pub still holds the placeholder key, so the agent of this build trusts a key that nobody holds: commit the public key that `release-signing.ts provision` wrote, with the constant `generate-release-key.ts` makes of it, before this commit reaches main (docs/operations/release-signing.md)",
    );
  const origin = signerOrigin(options.environment);
  const fields = signedFields(manifest);
  const token = await identityToken(options.environment, origin, fetchImpl);

  let response: Response;
  try {
    response = await fetchImpl(`${origin}${RELEASE_SIGN_PATH}`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${token}`,
        "content-type": "application/json",
      },
      body: JSON.stringify(fields),
      // The token goes to the signer's address and to no address that answers in its place.
      redirect: "error",
      signal: AbortSignal.timeout(30_000),
    });
  } catch {
    throw new Error(`the signer at ${origin} cannot be reached`);
  }
  const answer = await response.text().catch(() => "");
  if (response.status !== 200) {
    const code = (() => {
      try {
        const { error } = JSON.parse(answer) as { error?: unknown };
        return typeof error === "string" && /^[a-z0-9_]{1,64}$/.test(error)
          ? error
          : undefined;
      } catch {
        return undefined;
      }
    })();
    throw new Error(
      `the signer refused to sign ${manifest.version}: ${response.status}${code ? ` ${code}` : ""}`,
    );
  }
  const signature = ReleaseSignature.safeParse(answer.replace(/\n$/, ""));
  if (!signature.success)
    throw new Error("the signer's answer is not a signature");
  const path = join(directory, RELEASE_SIGNATURE_FILE);
  await writeFile(path, `${signature.data}\n`, { mode: 0o644 });
  await chmod(path, 0o644);
  return signature.data;
}

/**
 * The directory of each lock's build among the artifacts of a run, by the lock's name. An artifact
 * is `pgcf-node-release-<commit>[-os-<lock>]-<attempt>`: a job that ran again left one for each
 * attempt that finished, and the last one counts.
 */
export function buildDirectories(
  names: readonly string[],
  commit: string,
  locks: readonly string[],
): Map<string, string> {
  if (
    !/^[0-9a-f]{40}$/.test(commit) ||
    !locks.includes("main") ||
    new Set(locks).size !== locks.length ||
    !locks.every((lock) => lock === "main" || /^[0-9a-f]{12}$/.test(lock))
  )
    throw new Error(
      "a commit is 40 hex digits, and its locks are main and the 12 digits of each retained one",
    );
  return new Map(
    locks.map((lock) => {
      const pattern = new RegExp(
        `^pgcf-node-release-${commit}${lock === "main" ? "" : `-os-${lock}`}-([1-9][0-9]*)$`,
      );
      const newest = names
        .map((name) => ({ name, attempt: Number(pattern.exec(name)?.[1]) }))
        .filter(({ attempt }) => attempt > 0)
        .sort((a, b) => b.attempt - a.attempt)[0];
      if (!newest)
        throw new Error(
          `the job node-image kept no build with the lock ${lock}`,
        );
      return [lock, newest.name] as const;
    }),
  );
}

/** Reads the builds of a commit, holds them to each other and has every one signed. */
export async function signCommit(
  options: {
    commit: string;
    locks: readonly string[];
    artifacts: string;
    out: string;
    /** The commit's image definition, which the locks are read from. */
    definition: string;
  },
  signing: Parameters<typeof signBuild>[2],
): Promise<string[]> {
  // What is signed is what the commit says, not what a build says of itself.
  const committed = [MAIN_LOCK, ...(await retainedLocks(options.definition))];
  if ([...options.locks].sort().join(" ") !== [...committed].sort().join(" "))
    throw new Error(
      `the commit has the locks ${committed.join(", ")}, not ${options.locks.join(", ")}`,
    );
  const names = await readdir(options.artifacts);
  // actions/download-artifact puts the files of a pattern's only match into the directory itself.
  const directories = names.includes("pgcf-node.json")
    ? new Map([["main", "."]])
    : buildDirectories(names, options.commit, options.locks);
  const missing = options.locks.filter((lock) => !directories.has(lock));
  if (missing.length > 0)
    throw new Error(
      `the job node-image kept no build with the lock ${missing.join(", ")}`,
    );
  const builds: { lock: string; directory: string; manifest: Manifest }[] = [];
  for (const [lock, name] of directories) {
    const directory = join(options.artifacts, name);
    const manifest = await releaseManifest({
      imageDir: directory,
      binariesDir: directory,
      lockPath: join(directory, "packages.lock.json"),
    });
    const expected = createHash("sha256")
      .update(await readFile(lockFile(options.definition, lock)))
      .digest("hex");
    const lockSha256 = manifest.registration.os.package_lock.sha256;
    if (
      lockSha256 !== expected ||
      manifest.version !==
        commitReleaseId(
          options.commit,
          lock === "main" ? undefined : lockSha256,
        )
    )
      throw new Error(
        `the build with the lock ${lock} is ${manifest.version} with the lock ${lockSha256}, and the commit's is ${expected}`,
      );
    builds.push({ lock, directory, manifest });
  }
  // The name says that the software is the same: a node changes from one to the other without a new
  // agent or gateway, and one stands for the other where the API asks what was tested on what.
  const software = ({ registration }: Manifest) =>
    JSON.stringify([registration.binaries, registration.os.host_files]);
  for (const { lock, manifest } of builds)
    if (software(manifest) !== software(builds[0]!.manifest))
      throw new Error(
        `the build with the lock ${lock} holds other binaries or host files than the first`,
      );
  const signed: string[] = [];
  for (const { lock, directory, manifest } of builds) {
    const signature = await signBuild(manifest, directory, signing);
    const target =
      lock === "main" ? options.out : join(options.out, `os-${lock}`);
    await mkdir(target, { recursive: true });
    await writeFile(join(target, RELEASE_SIGNATURE_FILE), `${signature}\n`, {
      mode: 0o644,
    });
    signed.push(`${manifest.version}: ${signature}`);
  }
  return signed;
}

async function main(argv: string[], environment: Environment) {
  const [command, ...rest] = argv;
  const { values } = parseArgs({
    args: rest,
    options: {
      "image-dir": { type: "string" },
      binaries: { type: "string" },
      lock: { type: "string" },
      commit: { type: "string" },
      locks: { type: "string" },
      artifacts: { type: "string" },
      out: { type: "string" },
    },
  });
  if (
    command === "sign-commit" &&
    values.commit &&
    values.locks &&
    values.artifacts &&
    values.out
  ) {
    const locks: unknown = JSON.parse(values.locks);
    if (
      !Array.isArray(locks) ||
      !locks.every((lock) => typeof lock === "string")
    )
      throw new Error("--locks is a JSON list of names");
    const signed = await signCommit(
      {
        commit: values.commit,
        locks,
        artifacts: resolve(values.artifacts),
        out: resolve(values.out),
        definition: IMAGE_DEFINITION,
      },
      { environment, committedKey: await readReleaseKey(RELEASE_KEY_FILE) },
    );
    for (const line of signed) console.log(`signed ${line}`);
    return;
  }
  if (command === "sign" && values["image-dir"] && values.binaries) {
    const imageDir = resolve(values["image-dir"]);
    const manifest = await releaseManifest({
      imageDir,
      binariesDir: resolve(values.binaries),
      ...(values.lock ? { lockPath: resolve(values.lock) } : {}),
    });
    const signature = await signBuild(manifest, imageDir, {
      environment,
      committedKey: await readReleaseKey(RELEASE_KEY_FILE),
    });
    console.log(
      `signed ${manifest.version}: ${RELEASE_SIGNATURE_FILE} ${signature}`,
    );
    return;
  }
  throw new Error(
    "usage: sign-release.ts sign --image-dir DIR --binaries DIR [--lock FILE] | sign-commit --commit SHA --locks JSON --artifacts DIR --out DIR",
  );
}

if (import.meta.main) {
  main(process.argv.slice(2), process.env).catch((error: unknown) => {
    console.error(error instanceof Error ? error.message : "failed");
    process.exitCode = 1;
  });
}
