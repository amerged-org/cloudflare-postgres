# Release signing

A node runs a release as root: its agent downloads four binaries and installs the packages of a lock
with apt, and a node that AddNode installs or recovers boots the image of a release, whose agent trusts
whatever key it carries. The release key protects **both ways a node comes to run a release**:

- **The update path of the nodes that are running.** Their agent checks a signature that only a push to
  `main` of this repository can have made, and refuses every other release.
- **The install and reinstall path.** The API Worker checks the same signature with the public key, a
  constant of its code, when a release is registered and again when AddNode renders the installer for a
  node, so a node is installed only from an image whose digests the signer signed.

Without it, whoever held an administrator API key and write access to the archive bucket could have
registered a release of binaries or of an image of their own, and had every running node run the
binaries or a new node boot the image. The design is in the
[ULTRA plan](../architecture/cloudflare-convergence-and-serverless-plan.md) (sections 8 and 9.3); what the
key still does not protect is under "What is and is not protected".

## How it works

- **The key.** An Ed25519 pair. The private half is the Worker's secret
  `RELEASE_SIGNING_KEY`; the canonical successor is `pgcf-release-signer-next-v20261106`.
  During the owner-authorized custody rotation, the successor private/public pair is durably saved
  in the operator's ignored repository `.env.local`, mode 0600, and verified before any consumer
  activation. Existing correct local credentials and original file bytes are preserved. Private
  material never belongs in Git, logs, terminal output, CI variables or workflow artifacts.
  Cloudflare's ordinary secret API is write-only, but the owning Worker's code can read
  `env.RELEASE_SIGNING_KEY`. Workers edit access is therefore key access: an authorized private
  custody export can recover a still-bound key, and a malicious deployment can disclose it. The
  legacy `provision` command generates in memory and refuses an existing secret; it does not implement
  the saved-before-activation custody contract and is not used for this rotation. The public half is
  `apps/node-agent/release-signing.pub` (64 lower-case hex digits), compiled into the agent, and the
  generated API constant. A node has no setting, file or flag that changes the key it trusts.
- **Why not a GitHub secret.** A repository secret is handed to every workflow run of the repository, so
  a pull request from a branch of the same repository, or a run dispatched from any branch, with an
  edited `ci.yml`, could print it; an environment secret needs a branch policy that has to be created
  and checked before the secret is set, and it can be read by any job the policy admits. A secret that
  GitHub holds is also a secret that the job's code can read. Here no job holds a key at all.
- **What is signed.** The manifest of the release, one fixed text: the line `pgcf-release-manifest/v3`
  (so that a signature made for anything else, or for another version of the format, never verifies
  as a release's), then `release=<id>`, `image.zst=<sha256>:<size>` and `image.raw=<sha256>:<size>`
  (the compressed image the installer downloads and the raw disk it writes: the four facts it
  checks), the `<sha256>:<size>` of `pgcf-agent`, `pgcf-native-gateway`, `pgcf-archive` and
  `pgcf-wal-fetch`, the Debian snapshot, the `<sha256>:<size>` of the package lock and one
  `os.host_file=<path> <kind> <mode> <sha256>:<size> <apply>` line for each host file of the release
  in path order (`-` for the mode and digest of a mask), one `name=value` line each, every line ended
  by a line feed. The lock in turn pins every package and every download (cloudflared) a
  maintenance cycle installs, so the signature reaches all of them, and the host file lines pin every
  systemd unit, mask and configuration file the agent writes as root, with how each takes effect. The signature says nothing of the agent's own
  rules for the list (directories, modes, units, ways to take effect, the count): the agent holds
  the list to them when it writes the files, and an agent whose rules are older than the release
  installs its binaries and refuses the files. v3 is the image's
  version of the format and v2 the host files'; a release signed as v1 or v2 does not verify with an
  agent or an API that reads v3, and none is in the field. The contract is `signedReleaseManifest` in
  `packages/contracts/src/releases.ts`; the agent builds the same text of its desired page (which
  carries the image's four facts and never its URL: a node does not fetch the image), and a shared
  vector keeps the two equal. The kernel and the digests of packages and host files that a node
  reports are derived from the lock and the list and are not in it. The API checks the digest of the
  host files against the list at registration; the kernel and the digest of the packages, which the
  registration script derives from the lock, are taken as registered, and only the `os_converged`
  report reads them, so the first registration of a release id decides what that report compares with.
- **The signer** takes `POST /sign` and nothing else (every other path is 404, every other method 405).
  The caller sends the manifest's fields, which `ReleaseManifestFields` in the contracts defines, as
  JSON, with a GitHub Actions OIDC identity token as the bearer credential. The signer checks the
  token's RS256 signature against GitHub's keys (`token.actions.githubusercontent.com/.well-known/jwks`,
  kept for five minutes and fetched again, at most once in half a minute, for a key id it does not
  know), and then these claims, each with a refusal of its own:

  | Claim | Must be | Refusal |
  | --- | --- | --- |
  | signature, `alg` | GitHub's key, `RS256` | `token_signature`, `token_algorithm`, `token_key_unknown` |
  | `iss` | `https://token.actions.githubusercontent.com` | `token_issuer` |
  | `aud` | the signer's own https origin, the address the run reached it at | `token_audience` |
  | `exp`, `nbf` | current, with a minute of skew | `token_expired`, `token_not_yet_valid` |
  | `repository`, `repository_owner` | the variable `SIGNER_REPOSITORY` and its owner | `claim_repository`, `claim_repository_owner` |
  | `repository_id`, `repository_owner_id` | the variables `SIGNER_REPOSITORY_ID` and `SIGNER_REPOSITORY_OWNER_ID`, GitHub's numeric ids, which a rename, a transfer or a deletion of the name does not move | `claim_repository_id`, `claim_repository_owner_id` |
  | `ref` | the variable `SIGNER_REF` (`refs/heads/main`) | `claim_ref` |
  | `event_name` | `push` (not a pull request, not a dispatch) | `claim_event_name` |
  | `job_workflow_ref` | `<repository>/<SIGNER_WORKFLOW>@<ref>` (`.github/workflows/ci.yml`) | `claim_job_workflow_ref` |
  | `runner_environment` | `github-hosted` | `claim_runner_environment` |
  | `environment` | `release`, the protected environment of the `sign-release` job in `ci.yml` (its required reviewer who did not push, and its branch rule, are repository settings the owner keeps) | `claim_environment` |
  | `sha` | 40 hex digits, and the manifest's release id is `sha-<its first 12 digits>` | `claim_sha`, `release_not_of_commit` |

  The variables are in `apps/release-signer/wrangler.jsonc`, which holds no secret and no account id and
  is tracked; a fork changes them (`gh api repos/OWNER/REPO --jq '.id, .owner.id'` prints the two ids).
  The ids matter because a name can be freed and taken by someone else: whoever re-creates
  `amerged-org/cloudflare-postgres` after a rename, a transfer or a deletion and pushes a `ci.yml` to its
  `main` gets tokens with the right names and other ids, which the signer refuses. After a transfer or
  rename of the repository the signer refuses everything until the variables are updated and the Worker
  is deployed again. The signer validates the manifest's fields strictly (no key
  beyond them, every value against its pattern; `manifest_invalid`), builds the text itself with the
  domain line above, signs it with WebCrypto Ed25519 and answers with the signature as text, 128 hex
  digits and a line feed, which is the format that is stored. It signs nothing else. It logs the
  release id of what it signed and the code of every refusal, and no token, key or digest.
- **The signer keeps no state, and needs none.** Ed25519 is deterministic: the same facts give the same
  signature byte for byte, so asking twice with the same facts changes nothing. It does **not** limit
  what one token can have signed: the same token gets a valid signature for different digests under the
  same release id, and the signer cannot tell whether the digests are the build of that commit. What it
  ties together is the release id and the commit: a token can have `sha-<its own commit>` signed, or that
  with `-os-` and the first 12 digits of the sha256 of the package lock it posts, and no other name, with
  whatever digests it posts, until its `exp` plus the minute of skew. Which content a
  release id has is decided where it is registered: the API refuses a second, different spec for a
  registered version (409 for whoever registers second), R2 never overwrites a file of one, and every
  node checks each digest of its release against the signed text. So a leaked token, or any code that
  runs in the signing job, can have a signature made for digests of its own as the release of that
  commit, and the signature can be used by whoever holds an administrator key and write access to the
  bucket, the very threat the key exists for. Only the owner registering the real build first (the first
  registration of a release id stands, the API answers 409 to any later, different one, and the run's
  artifacts stay downloadable for 7 days) keeps such a release from being installable. Trusting the digests is trusting the workflow file on `main`,
  which is the next point.
- **Who asks.** The job `sign-release` of `.github/workflows/ci.yml`. It `needs: [changes, check, node-image]`,
  so a commit whose tests failed (`check` is the gate of the jobs that test the code: `static`,
  `rust`, which runs `cargo test` and with it the agent's verification tests, `edge-tests`,
  `api-tests`, `other-tests` and `kernel`; a push to `main` runs all of them, only a pull request may
  leave some out, `scripts/ci/scope.ts`) or whose image did not build and boot is never signed; it runs only on a push to `main` of this
  repository (not of a fork), has `id-token: write` and holds no secret and no environment, downloads
  the artifact of every release that `node-image` built, one for each package lock, and runs
  `scripts/operations/sign-release.ts sign-commit`. That fails before anything is signed when a lock has no
  build, the lock in a build has another sha256 than the lock file of the checked-out commit (the one of
  `main` too), a build bears another name than its commit and lock, or two builds differ in a binary or a
  host file. For each release it asks GitHub for an identity token for the signer's address (the repository variable
  `RELEASE_SIGNER_URL`, an origin) as its audience, posts the manifest's facts to the signer and keeps
  the answer in the artifact `pgcf-node-signature-<commit sha>-<run attempt>`, as `release.sig` or, for a
  retained lock, `os-<lock>/release.sig`. It installs dependencies with `--ignore-scripts` and restores no cache that another job wrote. **That
  does not keep other code away from the token's credential:** with `id-token: write`, the runner's
  `ACTIONS_ID_TOKEN_REQUEST_URL` and `ACTIONS_ID_TOKEN_REQUEST_TOKEN` are in the environment of every
  step of the job (the actions it uses, `toolchain.mjs`, pnpm, the registration script's dry run and
  every module `sign-release.ts` imports), and `node-image` runs the locked dependencies and produces the
  bytes that get signed. See "The trust root". The job **fails** on a push to `main` when
  `RELEASE_SIGNER_URL` is not set, when the signer cannot be reached or answers anything but 200 with a
  signature, and while `release-signing.pub` still holds the placeholder key; it is not run, and the run
  is red, when `check` or `node-image` failed. `scripts/ci/release-signing-workflow.test.ts` fails if
  the job names a secret or an environment, drops a need, takes more permissions than the checkout and
  the token, restores a cache, if `id-token: write` is granted to any job but this one and the
  dispatch-only `external_probe` (which attests its report and whose token says `workflow_dispatch`,
  which the signer refuses), or if a step could pass over the signing. A pull request, a run of another
  branch or a dispatched run, even with an edited `ci.yml`, gets no signature: its token names another
  `ref`, `event_name`, `job_workflow_ref` or `environment`, and the signer does not accept it.
- **Registration.** `register-node-image.ts` reads `release.sig`, checks it against
  `apps/node-agent/release-signing.pub` of **its own checkout** and stops before it uploads anything if
  it does not verify, so that no release that every node would refuse is ever registered. That key must
  be the one the build's agent carries and the API Worker was built with: **register only from a
  checkout of exactly the commit that was built** (`git switch --detach <sha>`), never from another
  one. It sends the signature in the registration, which the API checks (next point) and stores in the
  release's immutable spec. `GET /v1/fleet/releases/{id}` shows it as `spec.signature`, and the Worker
  serves it, to anyone, as the text of `/node/v1/releases/{id}/release.sig`.
- **The API Worker.** It holds the public key as a constant of its code, `RELEASE_PUBLIC_KEY` in
  `packages/contracts/src/release-key.generated.ts`, which `native/generate-release-key.ts` writes from
  `apps/node-agent/release-signing.pub` (the file the agent's build reads) and `--check` compares in
  `pnpm test` and so in CI: the constant and the file cannot differ on a commit that is green. No
  setting, secret, request or administrator key changes it; only a deployment of the Worker's code
  does. It rebuilds the manifest from the spec's own facts under the release id
  (`releaseSignatureVerifies`, WebCrypto Ed25519) and verifies the stored signature, in two places:
  - **At registration** (`PUT /v1/fleet/releases/{id}`): a signature that is missing, made by another
    key, made for another release, or made for other digests than the registration states (the image's
    four facts, a binary, the lock, the snapshot, a host file) is refused with 400
    `invalid_request` ("signature is not the release key's signature of this release's manifest")
    before the bucket or the database is read, and nothing is stored.
  - **When AddNode renders the installer** (adopt, order and recover alike, `driveNodeInstall`): the
    region's release row is verified again before any token is issued or rescue requested, so a row
    edited in D1 or registered before the API checked can never be installed. An unverifiable row
    leaves the addition `audited` with `install_blocker: release_unverified` (`GET
    /v1/nodes/additions/{id}`); no installer is rendered, and the next pass (30 s) asks again, so
    assigning a signed release is enough. AddNode makes 288 passes (about 2.4 h) and then ends, but
    the capacity step of the minute cron starts it again: every addition belongs to a region with a
    node policy (a request for a region without one is refused with 409 "Region capacity policy has not
    been configured", and a policy is only ever changed, never deleted), and each minute that step starts the workflow of the
    region's oldest addition that is neither `ready` nor `cancelled`, so an ended AddNode carries on
    within about a minute and asks again; nothing has to be requested or cancelled. An audited
    recovery has its server bound already (`provider_instance_id` is set) and the cancel route refuses
    it with 409, so cancelling is no way out for it either. If a region holds
    more than one such addition, the older one is started first and the others follow when it is
    `ready` or `cancelled`. The installer in the rescue system
    then checks the four image facts it is given, as it always did: its userData is rendered by the
    Worker from the verified spec and carries the installer script itself, so a second verifier inside
    the rescue system would sit where whoever can alter the userData could also alter it.
  A node's desired page carries the image's four facts (`release.image`, never its URL) so that the
  agent can build the same text.
- **The node.** Before it downloads, stages or installs anything of a release, and before a maintenance
  cycle plans the packages of its lock, the agent reads that file, builds the manifest of its desired
  page and checks the signature with the compiled-in key. A release that fails stays where it is: the
  node keeps running its current binaries, nothing of the release is fetched, and the node reports
  the event `release_refused` with the class `release_signature_missing` (the API has no signature
  for it) or `release_signature_invalid` (it is not the key's signature of this release). A maintenance
  order for it fails with the same class as `result_reason`. A signature that could not be read (the
  network, a server error) is not a verdict: the agent tries again with the next page, and an order
  fails with `signature_not_read`.

## Setting it up (once, by the owner)

These are historical first-install bootstrap steps. They do not implement the current custody
rotation below. Never run legacy `provision` against either the retained old signer or the already
saved successor during this rotation. It cannot overwrite an existing secret, and making another
key before durable custody would violate the current contract.

The order matters, because of what each step makes possible. Nothing in these commands is a secret, and
no step prints one.

1. **Deploy the signer.** From `apps/release-signer`, with the Cloudflare credentials of the account
   that holds the control plane (the variables Wrangler reads; `pnpm install` has been run):

   ```sh
   cd apps/release-signer && pnpm exec wrangler deploy
   ```

   The Worker is `pgcf-release-signer-dev`, reachable at its `workers.dev` address (Wrangler prints it;
   it is also in the dashboard under Workers). It has no secret yet, so every request is refused. A
   fork edits the variables in `wrangler.jsonc` first (the repository, its numeric id and its owner's, the
   ref and the workflow file).

2. **Provision the key, once.** The command makes the key pair in memory, sets the private half as the
   Worker's secret through the Cloudflare API, and only after the API accepted it writes the public key
   to `apps/node-agent/release-signing.pub`. The API token (permission Workers Scripts: Edit on the
   account) and the account id are read from the environment variables whose **names** you give; a
   value never goes on the command line:

   ```sh
   node scripts/operations/release-signing.ts provision \
     --token-env CLOUDFLARE_API_TOKEN --account-env CLOUDFLARE_ACCOUNT_ID
   ```

   It prints the public key's fingerprint (the sha256 of its 32 bytes) and the next steps, and nothing
   else about the key. It **never replaces a secret**: it refuses, whatever else is given, while the
   Worker already holds `RELEASE_SIGNING_KEY` (it lists the secrets by name first), because the secret
   cannot be read back and the one in the Worker may be the only copy of the key every node trusts. It
   also refuses while the committed public key is not the placeholder; `--rotate` lifts only that second
   refusal, for the key change below (to a Worker that holds no secret), never for a second first key.
   A failure of any step leaves the previous state: nothing is written to the file unless the API
   accepted the secret, and the file is replaced all at once. If the file cannot be written after the
   secret was set, the error contains the public key to put there (it is no secret). If the API's answer
   to the secret never arrives, the error says that it is not known whether the Worker holds a new key,
   gives the public half, and leaves the file unchanged; the Worker held no secret before the command,
   so delete the one it may hold with `cd apps/release-signer && pnpm exec wrangler secret delete RELEASE_SIGNING_KEY --name <worker>`
   and run the command again.

3. **Commit the public key and set the variable.** Write the key into the API Worker's constant, commit
   both files on the branch that carries this design, and set the repository variable to the signer's
   origin (no path, no trailing slash needed):

   ```sh
   node packages/contracts/native/generate-release-key.ts
   git add apps/node-agent/release-signing.pub packages/contracts/src/release-key.generated.ts
   gh variable set RELEASE_SIGNER_URL --body "https://pgcf-release-signer-dev.<subdomain>.workers.dev"
   ```

   `pnpm test` runs `generate-release-key.ts --check`, so a commit that changes one of the two files
   without the other is red.

4. **Merge only with the real key on the branch.** This is a precondition: **the real public key must be
   on the branch before it merges.** A commit of `main` whose key file is still the placeholder is
   never signed: `sign-release.ts` fails with a message that says so, because a build of the placeholder
   would be signed with a key that its agent does not trust, and every push to `main` is then red at the
   job `sign-release` and nothing reaches a node. The same is true while `RELEASE_SIGNER_URL` is unset
   or the signer is not deployed. Once the cause is fixed, re-run the failed jobs of the run of the
   commit that carries the real key: the signing job downloads the artifacts of the build jobs and does
   not build again.

5. **Deploy the API of that commit.** Its migrations remove the releases that were registered before
   they were signed as the current manifest version (`0077` without a signature, `0079` before the host
   files, `0080` before the image) and the region assignments that name them; the nodes keep what they
   run. From this deploy the API verifies every registration and every installer it renders with the
   key of this commit. Run the migrations and the Worker's deploy one after the other without a pause:
   until the Worker is deployed, the one that still runs accepts a registration of the older format
   without checking its signature, and an administrator who registers one for the id of the new release
   in between takes the id; the real registration does not succeed until that row is deleted from D1.

6. **Download the artifacts and register.** A run of `main` keeps two artifacts for 7 days: the release
   files (`pgcf-node-release-<sha>-<attempt>`) and the signature (`pgcf-node-signature-<sha>-<attempt>`).
   Check out the commit that was built (`git switch --detach <sha>`), then register with
   `--signature` naming the downloaded `release.sig`; the registration section of
   [infra/node-image/README.md](../../infra/node-image/README.md) has the commands. Assign the release to
   the region.

7. The agents that are running now know no signatures: they install the release by its digests, as
   before. The agent that starts from it is the first that verifies, and every later release is
   checked.

## Changing the manifest

A new version of the manifest changes four things at once: what CI posts to the signer and what the
signer accepts (`ReleaseManifestFields`, the signer builds the text itself), the text an agent builds from
its page, the text the API rebuilds from a spec, and the page the API serves. The order that never leaves
a push to `main` unsigned for long and never installs a release nobody could verify is:

**Two releases first.** An agent builds the signed text from its page, so a node whose agent builds
the older text refuses a release signed for the new one (`release_signature_invalid`) and only a hand
replacement of its agent moves it. A change of the manifest is therefore two releases (the last
row of the table in plan 9.3, "Changing the page"): the first ships an agent that verifies both
texts (the page carries the new fact as an optional property, which agents that do not know it
ignore), registered and signed in the older format; when every node runs it (`converged`), the
steps below switch the signer, the API and CI to the new text. Doing the steps below for a node
that has not taken the first release is the case that needs the hand replacement.

1. Deploy the signer from a checkout of the branch tip that is about to be merged (`cd
   apps/release-signer && pnpm exec wrangler deploy`). The signer bundles the manifest's contract
   (`ReleaseManifestFields`), so the checkout has to hold the new one even where the signer's own files
   did not change; a checkout of the merge commit does as well. Until `main` carries the new CI, a
   push to `main` is signed by a signer that expects the new fields and is refused
   (`manifest_invalid`), so do the next two steps without a pause.
2. Merge. The job `sign-release` signs the new manifest. If the merge came before the deploy of the
   signer, the job is red; deploy the signer and re-run the failed jobs of that run (the job downloads the
   builds' artifacts and does not build again).
3. Deploy the API of the merge commit with its migrations, the migrations and the Worker one after the
   other without a pause. The reason in step 5 of "Setting it up" (the Worker that runs before the
   deploy accepts a registration without checking its signature) holds for the first transition only:
   a later version is replaced by a Worker that already verifies, which refuses a registration signed
   for the new manifest, so there is no id to take in between, and the pause only keeps the nodes
   without an assigned release for longer. The migrations remove the releases of the older format and
   their region assignments (the nodes keep what they run, and an agent that cannot read the new page
   gets none, because no release is assigned).
4. Download the two artifacts of that run, check out the commit that was built, register the release
   (`register-node-image.ts`, `--signature`) and assign it to the region from revision 0
   ([infra/node-image/README.md](../../infra/node-image/README.md)). The API refuses a release signed for
   the older format with 400, and a node whose agent builds only the older text refuses this release
   (`release_signature_invalid`) and needs the one-time replacement of its agent
   ([operator-installation.md](operator-installation.md), "Replacing the agent by hand"); the agent of
   this release is the one to put there.

## Rotating the key

Keep the old signer and its CI URL while preparing two exact releases. **T** carries the new public
key but is signed by the old key; **F** is signed by the saved new key. Both complete MAIN builds and
both original signatures must be durably pinned before any live T assignment. Correct local keys
are kept; only an unknown or lost authority enters this rotation.

1. Verify the saved canonical Ed25519 pair against its public identity and unique local assignments.
   Save every successor before any consumer activation. Reuse the already staged, disabled successor
   Worker and its immutable version; keep the same signer code and five GitHub OIDC policy fields.
   Do not generate another pair, overwrite either secret, or run legacy `provision --rotate`.
2. Merge T with both public files changed together. Keep `RELEASE_SIGNER_URL` on the old signer.
   Require every MAIN CI job and the OLD-signature job to pass. Preserve the exact run, attempt,
   artifact IDs and archive digests; verify all seven original release members and the original
   `release.sig` against the OLD public key from Git history. Pin image, binary, package, kernel and
   host-file facts. A pull-request artifact, rebuilt file or locally re-signed manifest is not this
   gate. Keep the OLD public override as a real mode-0600 file in a mode-0700 operator directory;
   never reopen stdin as a filename payload.
3. After that pin and a separate owner go, deploy only the saved successor version at 100% while
   workers.dev and previews remain disabled. Verify its exact modules, settings, six bindings and
   absence of other resource/route references. Separately enable only its workers.dev URL, with
   previews disabled, and verify the readback. An unauthenticated 404 or 401 proves only the limited
   endpoint/refusal behavior; it does not prove an OIDC-authorized signature or the bound private key.
4. With a separate CI-variable go, point `RELEASE_SIGNER_URL` at the saved successor. Prepare F with
   the tracked signer name `pgcf-release-signer-next-v20261106`, unchanged code and OIDC policy.
   Merge F only after T's original OLD-signature pin. Require every F MAIN job and its genuine
   NEW-signature job to pass, verify that original signature with the saved NEW public key, and pin
   its original release files and complete OS facts. This is the actual successor key/OIDC-use
   acceptance. **F must be ready before T goes live.** Keep the old signer available throughout.
5. Register original T while the API still verifies with the OLD key, using the explicit OLD-public
   override and the exact T artifacts. Preserve all existing native qualification IDs when adding
   the qualified T and F IDs. Recheck physical node UIDs, region revisions, current scopes, SQL
   witnesses and purchase controls; assign T one region at a time using revision CAS.
6. Observe the fresh T agent identity and binary pins against the original pinned artifact, with
   unchanged kernel, package and host-file facts. Its embedded NEW key cannot verify T's own OLD
   signature. That specific bridge condition requires its explicit semantic gate; it is not general
   permission to accept another refusal or to claim an ordinary maintenance result. **Do not run T
   maintenance.** Both nodes must reach the qualified T identity before the API changes its key.
7. Deploy the NEW-public API code from F, explicitly inheriting every current raw secret, plain
   setting, namespace/resource binding, ingress and schedule from the pinned current API version.
   Do not repopulate opaque runtime values from a partial local environment or delete historical
   release rows. Register the already pinned NEW-signed F and assign it to both regions with fresh
   revision CAS. Keep additions and purchases closed during the signature transition.
8. Require fresh F identity, signed spec and OS convergence on both nodes, then fresh F maintenance
   and owned HTTP/WebSocket SQL acceptance in each region, with the complete applicable credential
   scopes and recovery checks. Only after this final acceptance may a separately authorized action
   retire old signing authority. Retain old public keys and immutable artifacts for offline history;
   do not delete the old signer as an intermediate cutover step.

The legacy provisioning CLI still refuses to replace a secret, but it generates a new key before
providing local custody. That behavior is not a substitute for this controlled saved-key protocol.
The local custody copy remains private and must never be passed to CI; CI receives only its normal
short-lived GitHub identity token and obtains the public signature from the Worker.

## If the secret is lost or may have been disclosed

First distinguish an unknown local value from a missing authority. A correct retained local key is
verified against the trusted public identity and kept. If the Worker still holds the key, an explicit
owner-authorized private custody export may recover it; the normal Cloudflare API cannot read it.
Use the qualified [private export path](custody-export.md), preserve its purpose/identity checks and
never publish an export endpoint or raw key. Recovery material and signatures stay private or in
owner-approved public-key artifacts, according to their type.

If no trusted copy or signing authority survives, running nodes retain their databases but cannot
accept a newly signed release under their old trust root. Use an approved recovery plan with verified
Production backups before changing trust or reinstalling anything. Do not delete a remaining secret,
Worker or database volume merely to make legacy provisioning run.

A suspected disclosure is an incident, even when the signer still works: whoever can deploy its code
can retain the key, and restoring the original code does not undo that disclosure. Review the
signatures and release provenance in the affected interval under the incident's explicit containment
plan. Preserve the verified recovery path; a successful signature alone does not prove that authority
was never disclosed.

## What is and is not protected

- **Protected: the update path of the nodes that are running.** An agent installs only a release that
  the key signed, so an administrator API key together with write access to the archive bucket can no
  longer make a running node run a binary of its own.
- **Protected: the install and reinstall path.** The API refuses to register a release whose signature
  is not the key's signature of its own manifest, which includes the image's compressed and raw sha256
  and size, and refuses to render an installer from a release row that does not verify, however the row
  got into D1. The installer writes only an image with those four facts. So an administrator API key
  together with write access to the archive bucket can no longer have AddNode install or recover a node
  from an image of their own: the image would have to carry the signer's signature of its digests, and
  a signature of other digests, of another release or by another key is refused (400 at registration,
  `release_unverified` at the install).
- **Not protected: a rollback.** The signature says what a release is, not that it is the newest. An
  administrator can still assign an older, signed release to a region, and AddNode then installs the
  older signed image. That is how a bad release is rolled back, so it stays possible; an old release
  with a known flaw is as installable as it was when it was signed. A rollback past the release that
  introduced the pool of slots is also unsafe while a database runs in a slot: the older agent knows
  no slots and starts a second postmaster on its data directory. Placement on the node must be
  closed and every database of the node must sleep first ([the rule](../../apps/node-agent/README.md#slots),
  under "Rolling back to an earlier release").
- **The trust root.** Three things, and nothing smaller.
  - *The workflow on `main`.* The signer authenticates the workflow, not the bytes. The identity token's
    credential is in the environment of every step of `sign-release`, so what can sign is the file
    `ci.yml` on `main`, the pinned actions it uses, and the locked dependencies that `node-image` (which
    builds the bytes that are signed) and `sign-release` run. Whoever can push to `main`, change
    `ci.yml` there, or get code into one of those dependencies can have digests of their choosing signed.
    A token that leaks can have **any** digests signed as `sha-<its own commit>` until its `exp` plus a
    minute of skew (a few minutes after it was issued). Code that runs in the job does not need to take
    a token: it takes the credential that mints them (`ACTIONS_ID_TOKEN_REQUEST_URL` and
    `ACTIONS_ID_TOKEN_REQUEST_TOKEN`, named under "Who asks") and can keep minting fresh tokens, each
    bound to `sha-<its own commit>`, for as long as that credential is valid, which is at least until the
    job ends (`timeout-minutes: 30`). In both cases only the owner registering the real build first,
    which the API's 409 enforces for the second, different registration, stops that release from being
    installable.
  - *Workers edit access to the Cloudflare account.* Whoever can deploy a version of the signer Worker
    (an account member, or any API token with Workers Scripts: Edit) can deploy code that returns
    `env.RELEASE_SIGNING_KEY` and keeps the key permanently, or that signs anything. Redeploying the real
    code does not undo a disclosure: see "If the secret is lost or may have been disclosed". The same
    access to the **API Worker** is the same power over the install path: its public key is a constant of
    its code, so whoever deploys a version of it with another key or without the check can register and
    install whatever they like, and so can whoever writes the D1 rows or the installer's userData through
    the account. An administrator API key cannot do any of this: it reaches the Worker only through the
    routes, which check.
  - *The signer's secret*, which is the same key: whoever holds it signs any release (see above for
    who can read it).

  Branch protection of `main`, who holds administrator rights on the repository, the lockfile review, and
  who holds Workers edit rights or API tokens in the account are the controls here.
- **The channel from the Worker to the instance.** The installer's script and its parameters travel
  as the rescue's userData through Contabo's API, and the installer checks the image against the
  digests in them. Whoever can alter the userData (the Cloudflare account that renders it, the Contabo
  account that delivers it) can alter the check with it; the key protects what the Worker is willing to
  render, not that channel.
- **Binaries after install.** The agent checks digests when it downloads; an attacker who is already
  root on a node is outside this control.

## Checking it

- `cd packages/contracts && pnpm test` (the generators' `--check`, including that the API's key
  constant is the committed `release-signing.pub`, and the contract's tests, which verify a
  signature for the release it was made for and for nothing else), `cd apps/api && npx vitest run`
  (registration with a wrong, a foreign, a stale or a missing signature is refused and nothing is
  stored; an installer is rendered only from a row that verifies; the tests sign with a key of their
  own, which `vitest.config.ts` substitutes for the generated constant),
  `cd apps/release-signer && npx vitest run` (the signer's
  tests run in workerd, with a key and an RSA JWKS made at test time, and check a signature with the
  text the agent verifies) and
  `node --test scripts/operations/*.test.ts scripts/ci/*.test.ts` (the provisioning command against a
  Cloudflare API on the loopback interface, the CI step against a stand-in signer and token endpoint, and
  the structure of the workflow). No key material is in the repository.
- The first push to `main` after the setup is the live check: the job `sign-release` is green and its
  dry run says `signature verifies`. The signer's logs (Workers Logs of `pgcf-release-signer-dev`) hold
  one `signed` line with the release id for it, and a `refused` line with a code for every other
  request.
- The first registration after the API of a build with the key is deployed is the live check of the API
  side: `PUT /v1/fleet/releases/{id}` with the signature of the build is 200, and the same body with one
  digit of the image's sha256 changed is 400 with a message about the signature. AddNode of a node with
  the signed release assigned renders its installer; with a row that does not verify, the addition's
  `install_blocker` reads `release_unverified`.
- A node that refuses a release says so in its events (`release_refused`, Workers Logs line
  `node_event`) and with `POST /v1/nodes/{id}/diagnostics`
  ([recovery.md](recovery.md#looking-at-a-node)).
