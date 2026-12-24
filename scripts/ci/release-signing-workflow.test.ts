// SPDX-License-Identifier: Apache-2.0
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

const workflow = await readFile(
  new URL("../../.github/workflows/ci.yml", import.meta.url),
  "utf8",
);
const jobs = Object.fromEntries(
  workflow
    .slice(workflow.indexOf("\njobs:\n") + "\njobs:\n".length)
    .split(/^ {2}(?=[a-z_-]+:\s*$)/m)
    .filter((job) => job.length > 0)
    .map((job) => [job.slice(0, job.indexOf(":")), job] as const),
);
const signer = await readFile(
  new URL("../../apps/release-signer/wrangler.jsonc", import.meta.url),
  "utf8",
);
/** The lines of a YAML text that are not comments. */
const code = (text: string) =>
  text
    .split("\n")
    .filter((line) => !/^\s*#/.test(line))
    .join("\n");

test("the signing job holds no secret: it proves itself to the signer with its run's identity token", () => {
  // A secret of the repository is handed to any branch's workflow, and the key is not a secret of
  // GitHub at all: it is the signer Worker's, which nobody can read. No job names it, and the
  // signing job names no secret of any kind. Its one environment is `release`, which the signer
  // requires in the token: the owner's protection rules on it are what keep a push from signing alone.
  assert.doesNotMatch(code(workflow), /RELEASE_SIGNING_KEY/);
  const job = code(jobs["sign-release"]!);
  assert.doesNotMatch(job, /secrets\./);
  assert.equal(job.match(/^ {4}environment:/gm)?.length, 1);
  assert.match(job, /^ {4}environment: release$/m);
  assert.doesNotMatch(job, /GH_TOKEN|github\.token/);
  // A commit whose `check` job failed (cargo test runs the agent's signature tests there) is not
  // signed, and neither is one whose image did not build and boot.
  assert.match(job, /^ {4}needs: \[changes, check, node-image\]$/m);
  assert.match(
    job,
    /^ {4}if: github\.event_name == 'push' && github\.ref == 'refs\/heads\/main' && !github\.event\.repository\.fork$/m,
  );
  // The checkout and the identity token, and nothing else: the download of this run's artifacts
  // takes no token of the job (the step names no `github-token`), so it needs no `actions: read`.
  assert.match(
    job,
    /^ {4}permissions:\n {6}contents: read\n {6}id-token: write\n {4}steps:/m,
  );
  assert.doesNotMatch(job, /github-token/);
  // Every step of this job can read the runner's credential for the identity token, so it imports no
  // cache that another job wrote: it installs from the registry against the lockfile's digests.
  assert.doesNotMatch(job, /^ *cache:/m);
  // The signer's address is a variable of the repository (an origin; it is no secret) that only the
  // signing step reads.
  assert.equal(workflow.match(/vars\.RELEASE_SIGNER_URL/g)?.length, 1);
  const step = job.slice(job.indexOf("- name: Sign the release"));
  assert.match(
    step,
    /^ {8}env:\n {10}RELEASE_SIGNER_URL: \$\{\{ vars\.RELEASE_SIGNER_URL \}\}\n {10}PACKAGE_LOCKS: \$\{\{ needs\.changes\.outputs\.package_locks \}\}\n {8}run: \|\n/m,
  );
  assert.match(step, /node scripts\/operations\/sign-release\.ts sign-commit /);
  // No dependency runs a script while the job holds the credential for the token, and the install
  // is before the step that signs.
  assert.match(job, /pnpm install --frozen-lockfile --ignore-scripts$/m);
  assert.ok(job.indexOf("pnpm install") < job.indexOf("sign-release.ts sign"));
});

test("a push to main is never signed by skipping: nothing in the signing job can pass over its signing step", () => {
  const job = code(jobs["sign-release"]!);
  // The one condition is the job's own (a push to main of this repository, not of a fork); a step
  // that is conditional, or may fail without failing the job, could leave a release unsigned and green.
  assert.equal(job.match(/^ +if:/gm)?.length, 1);
  assert.doesNotMatch(job, /continue-on-error|\|\| *(true|:)|set \+e/);
  // The step fails when the signer's address is missing, when it cannot be reached, when it refuses,
  // and while the committed key is the placeholder: sign-release.ts's tests, which run in this
  // workflow's `check` job, say so.
  assert.ok(
    job.indexOf("Sign the release") < job.indexOf("Keep the signature"),
  );
  assert.match(job, /if-no-files-found: error/);
});

test("only two jobs may request an identity token, and the one that is not the signing job runs only on a dispatch, which the signer refuses", () => {
  assert.doesNotMatch(
    code(workflow.slice(0, workflow.indexOf("\njobs:\n"))),
    /id-token/,
    "the workflow's own permissions grant none",
  );
  const holders = Object.entries(jobs).filter(([, job]) =>
    /id-token/.test(code(job)),
  );
  // `external_probe` attests its sanitized report (`actions/attest`, which needs the grant). It runs
  // only for a dispatched run, and the identity token of a dispatched run says `event_name:
  // workflow_dispatch`, which the signer does not accept: only a push signs.
  assert.deepEqual(
    holders.map(([name]) => name),
    ["external_probe", "sign-release"],
  );
  assert.match(
    code(jobs["external_probe"]!),
    /^ {4}if: github\.event_name == 'workflow_dispatch' && /m,
  );
  assert.equal(code(workflow).match(/id-token: write/g)?.length, 2);
  const build = code(jobs["node-image"]!);
  assert.doesNotMatch(build, /sign-release\.ts sign|RELEASE_SIGNER_URL/);
  assert.doesNotMatch(build, /^ {4}environment:/m);
  // The signing job takes the release files of this commit from this run by name, which survives a
  // re-run of the signing job alone or of one lock's build; sign-release.ts takes each lock's last
  // attempt and refuses a lock without a build.
  assert.match(
    build,
    /name: pgcf-node-release-\$\{\{ github\.sha \}\}\$\{\{ env\.PGCF_RELEASE_SUFFIX \}\}-\$\{\{ github\.run_attempt \}\}/,
  );
  assert.match(
    jobs["sign-release"]!,
    /pattern: pgcf-node-release-\$\{\{ github\.sha \}\}-\*/,
  );
  assert.doesNotMatch(jobs["sign-release"]!, /run-id:/);
});

test("what the signer requires of a caller is what this workflow is: the one file, the ref, and the release name of its commit", () => {
  // The signer's variables name the workflow file and the ref that the job runs at.
  assert.match(signer, /"SIGNER_WORKFLOW": "\.github\/workflows\/ci\.yml"/);
  assert.match(signer, /"SIGNER_REF": "refs\/heads\/main"/);
  // The repository and its owner are named by GitHub's numeric ids too, which a rename, a transfer
  // or a deletion of the name does not move; without them the signer answers 500 to every request.
  assert.match(signer, /"SIGNER_REPOSITORY_ID": "[0-9]+"/);
  assert.match(signer, /"SIGNER_REPOSITORY_OWNER_ID": "[0-9]+"/);
  assert.match(jobs["sign-release"]!, /github\.ref == 'refs\/heads\/main'/);
  // The signer signs only `sha-<first 12 digits of the commit>`, with `-os-<first 12 digits of the
  // lock's sha256>` for a retained package lock: the names this job's builds give their releases.
  assert.match(
    jobs["node-image"]!,
    /--release "sha-\$\{GITHUB_SHA::12\}\$PGCF_RELEASE_SUFFIX"/,
  );
  assert.match(
    jobs["node-image"]!,
    /PGCF_RELEASE_SUFFIX: \$\{\{ matrix\.package_lock != 'main' && format\('-os-\{0\}', matrix\.package_lock\) \|\| '' \}\}/,
  );
  // The configuration is tracked, so it holds nothing private: no account, no secret, no zone.
  assert.doesNotMatch(
    signer.replace(/\/\/.*$/gm, ""),
    /account_id|RELEASE_SIGNING_KEY|secret|zone|route|d1_|r2_|kv_|\bservices\b|durable|queues|"ai"/i,
  );
});

test("the image that is signed is the image the build kept: its bytes and its summary travel in the artifact the signing job downloads", () => {
  // The manifest names the image's compressed and raw sha256 and size. `sign-release.ts` takes the
  // compressed ones from the file it hashes and the raw ones from the build summary, and refuses a
  // summary that does not describe that file, so both have to be in the artifact that
  // `node-image` keeps and `sign-release` downloads, and the build that wrote them is the
  // one whose name the signer ties to the commit.
  const collect = code(jobs["node-image"]!).slice(
    code(jobs["node-image"]!).indexOf("- name: Collect the files"),
  );
  assert.match(
    collect,
    /cp "\$PGCF_NODE_IMAGE_WORK\/out\/pgcf-node\.raw\.zst" "\$PGCF_NODE_IMAGE_WORK\/out\/pgcf-node\.json" \\/,
  );
  assert.match(
    collect,
    /path: \$\{\{ runner\.temp \}\}\/pgcf-node-image\/release\//,
  );
  const signing = code(jobs["sign-release"]!);
  assert.match(
    signing,
    /sign-release\.ts sign-commit --commit "\$GITHUB_SHA" --locks "\$PACKAGE_LOCKS" \\\n\s+--artifacts "\$RUNNER_TEMP\/releases" --out "\$RUNNER_TEMP\/signatures"/,
  );
  assert.match(signing, /path: \$\{\{ runner\.temp \}\}\/releases\n/);
});

test("a commit's software is compiled once and every package lock's image holds those bytes", () => {
  assert.equal(code(workflow).match(/--bin pgcf-agent --bin/g)?.length, 1);
  assert.match(code(jobs["node-binaries"]!), /cargo build --release --locked/);
  const build = code(jobs["node-image"]!);
  assert.match(build, /^ {4}needs: \[changes, node-binaries\]$/m);
  assert.match(
    build,
    /artifact-ids: \$\{\{ needs\.node-binaries\.outputs\.artifact_id \}\}/,
  );
  // Every lock is booted, not only built, and the list is the repository's own.
  assert.match(
    build,
    /package_lock: \$\{\{ fromJSON\(needs\.changes\.outputs\.package_locks\) \}\}/,
  );
  assert.match(build, /boot-test\.ts --image/);
  assert.match(
    code(jobs["changes"]!),
    /retained-locks\.ts matrix >> "\$GITHUB_OUTPUT"/,
  );
});
