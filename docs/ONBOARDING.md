# Onboarding wizard

After [installing the native executable](INSTALL.md), run these commands in
your OS terminal, not at the `roster>` prompt:

```text
roster --version
roster onboard
roster doctor
roster
```

The [Rust wizard](../rust/onboard.rs) configures an OpenAI-compatible
endpoint, fleet and local preferences. It does not install App credentials,
policy or workflows. There is no `/onboard` slash command or npm install step.

## Choosing a terminal

- **Windows x64 or ARM64:** use native PowerShell 7 and `roster.exe`. WSL
  is not required. Check `Get-Command roster` if the wrong binary starts.
- **Linux and macOS:** use `command -v roster` in the terminal where you
  installed it. If needed, run `source ~/.roster/env.sh`. Do not run the
  wizard as root to work around PATH or file permissions.
- **WSL:** install the Linux binary inside the distribution. Keep private
  settings on the Linux filesystem. Windows and WSL have separate homes.

vLLM may run inside WSL, on Windows, or on a DGX host. Its default API port
is **8000**, with base URL `http://127.0.0.1:8000/v1` when loopback reaches
the server. Depending on WSL networking mode, `localhost` in WSL may not
reach a Windows-hosted server. Paste the reachable Windows host IP
(`http://<windows-host>:8000/v1`) or DGX address into the endpoint prompt.
Roster does not guess that address, modify the network, or open firewall
ports. Use a secured endpoint or tunnel for access beyond loopback.

## Local and WSL discovery

`roster onboard` probes loopback addresses. `roster onboard --discover`
also checks comma-separated base URLs in `ROSTER_DISCOVER_HOSTS`. Neither
scans a subnet nor enumerates WSL distributions. These discovery requests
are unauthenticated model metadata probes with a two-second limit per URL.
Check the suggested URL carefully: the subsequent probe of the **selected**
endpoint can use the configured inference key. Use only a trusted server.

To discover additional models without changing the default, use
`/fleet discover` in the shell, adding `--save` to store eligible profiles.
Supply a reachable URL for hosts outside loopback, including WSL.

## Optional diagnostics

Skip to the [wizard steps](#wizard-steps) for ordinary setup.

### Optional Copilot offline diagnostics

Copilot is not an enabled provider. The independent diagnostic path for #572
does not satisfy #571's production runtime/capability or auth-mode gates.
It implements spec [5.2](FEATURE_SPEC.md#52-roster-and-staffing),
[5.7](FEATURE_SPEC.md#57-human-interface) and
[5.8](FEATURE_SPEC.md#58-operate-it), preserving sections 3 and 7.
The [worker design](COPILOT_WORKER_DESIGN.md) remains the gate definition,
not proof that a runtime is installed, qualified or entitled.

```powershell
roster doctor --copilot
roster doctor --copilot --opt-in --runtime "C:\approved-runtime\copilot.exe" --model exact-requested-model
```

In the shell use `/doctor copilot` with the same optional flags; single-quote
Windows paths containing spaces (for example, `--runtime 'C:\approved runtime\copilot.exe'`).
No opt-in
means no runtime inspection. `--opt-in` consents **only to offline diagnostics
for that invocation**, not execution, account access, model selection or a
saved setting. The optional runtime path is inspected for regular-file metadata
only; no PATH discovery, version command or external CLI is run. A regular file
does not prove executable identity/version, platform support or containment.
Explicit UNC/network paths, device namespaces and URI-like paths are rejected
before any filesystem inspection, even without opt-in, as are all ASCII C0
control characters and DEL. Local relative/absolute paths retain literal
internal spaces. Lexical validation cannot prove that an operator-selected
mounted drive or filesystem is local; the operator must choose a genuinely
local path. Roster does not probe network mounts to establish locality.
`--model` validates an exact requested ID without normalization, saving it,
probing it or assuming entitlement. Without provider contact, actual account,
auth source and model availability remain unverified. Copilot execution is
always reported blocked; CLI exit status is 1, including in a terminal.
Non-TTY reporting works without prompts or login and explains the separate
human terminal requirement. Invalid options exit with an explicit error.

Diagnostics never read private config, fleet settings, App key contents,
tokens, keychain/credential stores or `gh` credentials; they do not make network
requests, send model prompts, install dependencies or launch a process.
Existing doctor/warm, local onboarding and local/stub defaults are unchanged.
Signed-out, expired/revoked, policy/permission failures and unavailable models
have declared-state offline fixture coverage, not live account evidence.

Supported CLI environment tokens take precedence (`COPILOT_GITHUB_TOKEN`,
`GH_TOKEN`, `GITHUB_TOKEN`), followed by stored CLI OAuth and possible `gh`
fallback. These are risks to isolate, not authentication approval. Inference
must never inherit ambient human login or publishing `GITHUB_APP_*` credentials.
A clean child environment alone does not prove HOME/keychain isolation.
After independent capability/account approval, the human may consult the
[official authentication/logout guide](https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/authenticate-copilot-cli)
in their own terminal. Roster does not log in, collect codes, extract/display/
copy/delete credentials or start logout. Logout alone does not remove an
environment-token override; the human must review its source separately.
The [official install guide](https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/install-copilot-cli)
describes separate installation. Roster itself is a native Rust executable.

License, account/model policy, external repository-data disclosure, retention,
finite budget and spend authorization are unknown. No live setup, provider
enablement or inference follows from a successful metadata check. Full #572
remains open until #571 and explicit auth/data/account/model/spend gates permit
production setup.

### Optional NVIDIA OpenShell offline diagnostics and fleet bridge

OpenShell (`v0.1.x`) is an opt-in, deny-by-default kernel-enforced sandbox and
zero-knowledge inference provider router ([feasibility](OPENSHELL_FEASIBILITY.md),
[design](OPENSHELL_DESIGN.md)). Onboarding (`roster onboard`) does not require
OpenShell, Docker, or WSL to be installed. When you want to inspect OpenShell
readiness offline, run:

```powershell
roster doctor --openshell
roster doctor --openshell --opt-in --runtime "C:\approved\openshell.exe" --gateway http://127.0.0.1:8080 --policy "D:\repo\policy.yml" --provider rtx-3090-qwen
```

In the interactive shell use `/doctor openshell` with the same flags.
Diagnostics never open a network connection, start a gateway or container, or
read secret values, and report deterministic blocker codes
(`OPENSHELL_NOT_OPTED_IN`, `OPENSHELL_RUNTIME_UNPINNED`,
`OPENSHELL_GATEWAY_UNCONFIGURED`, `OPENSHELL_POLICY_MISSING`,
`OPENSHELL_PROVIDER_UNBOUND`, `OPENSHELL_LANDLOCK_UNVERIFIED`,
`OPENSHELL_LIVE_DISPATCH_UNAPPROVED`). Any profile onboarded in
`.roster/fleet.yml` can be compiled into an OpenShell `category: inference`
provider profile via `openshell::compile_fleet_provider_profile`, which maps
local loopback endpoints (`127.0.0.1`/`localhost`) to `host.openshell.internal`
and emits `placeholder_only: true` for `api_key_env` secrets while rejecting
`GITHUB_APP_*` credentials.

## Wizard steps

1. Run `roster onboard` in a terminal. The wizard displays the platform.
   Non-TTY input or output prints `roster onboard needs a terminal` and
   exits 1 before discovery or writing files.
2. Choose the LLM endpoint and an actual model. Prompts show defaults in
   brackets; Enter (including whitespace-only input) accepts that displayed
   value without asking you to retype it. This also applies to `[yes]` and
   `[no]` choices. A required model has no invented
   default and must be supplied when discovery is unavailable.
3. Answer local permission questions. Advanced settings are hidden unless
   requested. These preferences are not GitHub policy grants.
4. Review the endpoint, model, permissions, and destination. Answer
   `Confirm write .roster/config.yml? [yes]` before any config or ignore
   rule is written. Existing config also requires explicit overwrite
   consent; declining either confirmation preserves it. Changed private files
   keep timestamped ignored `.bak` copies of their previous bytes.
5. After the confirmed write, read the doctor result. Declining the final
   confirmation exits without changing configuration or fleet settings.

Pressing Enter at `Continue? [yes]` proceeds with the default profile.
The profile and config are written only after the final write confirmation;
Enter at `Confirm write .roster/config.yml? [yes]` accepts that confirmation.
`Show advanced settings? [no]` stays off on Enter. Invalid nonempty yes/no
answers still ask again; `[required]` marks missing input, not a default value.

`roster init` remains non-interactive: it copies examples without
overwriting existing files. It is not a substitute for confirming the
private config in the wizard. To add another endpoint, use the shell's
`/fleet add --id NAME --base-url URL --model ID --context N`. Use the
actual served ID and token capacity; `--context` is optional if reported.

Review **Config** and **Fleet** before saving. An existing private config
in the canonical repository wins, including when launched from a linked
worktree. Otherwise Roster checks machine settings and then the installation.
With no existing config, it uses the machine home when available, otherwise
the installation. `ROSTER_MACHINE_HOME` names the parent of `.roster`.
The wizard writes both private documents at the selected root and checks
ignore rules in a Git repository. See [configuration resolution](../rust/config.rs).

## Probing /v1/models

The suggested URL is the first discovered endpoint, the configured URL,
or `http://127.0.0.1:8000/v1` if neither is available.
Enter the API base URL, not the full models or chat-completions endpoint.

The wizard GETs `<base_url>/models` with a five-second total deadline,
including JSON parsing. It reads the OpenAI list shape `data[].id`,
prints the actual IDs, and defaults to the first one. A failed probe prints
`Model probe failed: unavailable` before asking for the actual served model ID.
It never displays an upstream body or error details, invents an ID, or
uses `unknown` as a fallback.

SGLang returns each model's maximum context as `data[].max_model_len` on
`GET /v1/models`. For example:

```json
{"data":[{"id":"served-model","max_model_len":1048576}]}
```

For the selected model, a positive safe integer becomes `llm.context_max`
and the default fleet profile's `context_max` without asking
`Model context tokens`. Discovery also accepts `max_context_length`,
`max_context_len`, `context_length`, `context_window`, and `context_max`.
If no valid limit is reported for that model, the existing token question
remains; another model's limit is never substituted. Zero, negative,
fractional, string, or unsafe values are not accepted as discovered capacity.
The token limit is separate from the Advanced context-pack character budget.

Confirmed ignored configuration records `llm.profile: vllm-local`,
the chosen `llm.base_url` and `llm.model`, `llm.provider: vllm`, and
`llm.api_key_optional: true`. A custom vLLM host is not replaced with
loopback when the config is read. Discovery is not a chat or internet-tool
probe; no network tool is added to the coder.
Seat HTTP requests to local/private-IP endpoints default to 20 minutes for
Spark/SGLang cold starts, while cloud hosts use 120s. Optional
`llm.request_timeout_ms` overrides that deadline and is preserved by onboarding
and model/effort updates. Discovery during the wizard remains a quick probe;
use `/doctor warm` inside the shell for a longer `/v1/models` readiness check.
It logs only warming host/status/elapsed metadata. See
[local cold starts](REPL.md#local-llm-cold-starts).
The wizard also seeds ignored `.roster/fleet.yml` with the selected
`default` endpoint/model, concurrency 1, and a reported or supplied token context limit
or `0` for unknown. It keeps other registered profiles and merges discovered
models with reported context limits. The [fleet catalog guide](FLEET.md)
describes the schema.

## Permissions and Advanced

After the model step, the wizard asks in order:

- `Allow publish through GitHub App? [yes]`
- `Require reviewer before publish? [yes]`
- `Allow run_test? [yes]`
- `Show advanced settings? [no]`

These flags do not grant contracts policy. Publishing still needs the App
and reviewed human-owned policy. The saved keys are `publish.enabled`,
`review.required`, and `tools.run_test`. Disabling tests does not silently
waive task acceptance checks, and making review optional does not remove
the reviewer or permit merging by a model.

Only Advanced displays internet/search preference, `Max tool turns [12]`,
and `Context char budget [8000]`. When entered, internet defaults yes but
only stores a flag; no network tool is implemented. Skipping Advanced
leaves the existing internet preference unchanged.

`loop.turns` controls the coder turn limit (the wizard accepts 1-64), and `context.budget`
controls the positive context-character budget. New onboarding starts with
12 turns and 8000 characters; skipping Advanced preserves an existing
saved loop/context budget. Legacy `reviewer.required`, `seat.turn_budget`,
and `seat.context_chars` configs remain supported, while the wizard writes
the canonical keys. Conflicting review aliases are errors, not silent defaults.

## App environment

When App publication is enabled, the wizard checks `GITHUB_APP_ID` and
`GITHUB_APP_PRIVATE_KEY_PATH` without printing their values. If both are
present it prints `App env present`; a missing, non-file, or inaccessible
PEM path produces a warning and setup continues. The key is inspected as
file metadata only: no PEM is created, read into a prompt, or copied into
`.roster`.

Use one GitHub App for all worktrees. On Windows, set **User** environment
variables using placeholders replaced locally:

```powershell
setx GITHUB_APP_ID "<app-id>"
setx GITHUB_APP_PRIVATE_KEY_PATH "<absolute-path-to-existing-pem>"
```

Restart the terminal after `setx`; an existing shell does not inherit the
new User environment. In Unix shells:

```sh
export GITHUB_APP_ID="<app-id>"
export GITHUB_APP_PRIVATE_KEY_PATH="<absolute-path-to-existing-pem>"
```

Never paste PEM contents or tokens into a prompt, config, or Git. Presence
checks are not App authentication, an installation-token probe, or policy
grants. Humans still own policy, workflows, and the external private key.

## Doctor after confirmation

After a confirmed write, onboarding runs [doctor](../rust/local_cli.rs)
in the native process. It validates the settings, installed Git image and
contracts pin, and reports the selected consumer Node and Cargo images.
Missing optional consumer tools limit the tasks that can run; they do not
by themselves prevent shell startup. Doctor is offline and does not verify
GitHub permissions, the vault or model availability.

Onboarding exits 0 only when the required checks pass. A failed doctor
exits 1 **after retaining the confirmed config**; fix the listed blocker:

- Set `ROSTER_GIT` to the absolute path of an approved Git executable.
- Initialize the contracts submodule for a missing vendor publisher.
- Correct an invalid selected tool path or private configuration.

Then run `roster doctor` again from the project. These are local preflight
checks, not GitHub policy grants, authentication, chat, or internet-tool probes.

## The vLLM model is not the GHCP publication model

The model selected in onboarding is saved as `llm.model`. It is the real
model served by the chosen vLLM endpoint and used for `roster run` by the
planner, coder, and reviewer. Keep that served ID: do not replace it with
a Copilot model name merely to publish a PR.

User environment `AI_MODEL` describes the model used for a GHCP agent's
publication. For this Copilot session, set the publisher's current-session
attribution in PowerShell when the reviewed feature worktree is ready:

```powershell
$env:AI_MODEL = "GPT-6.1-Sol"
$env:AI_PROVIDER = "github-copilot"
node vendor\github-agent-contracts\scripts\agent-pr.mjs --message "<conventional subject plus Model, Summary, and test instructions>" --model GPT-6.1-Sol --merge-when-green
```

If using Windows User environment via `setx`, restart the shell before
publication. This environment metadata does not grant App or policy
capabilities. Roster-managed publication uses the completed coder's
actual model, provider, and reported usage instead; an onboarding config
with `llm.model` keeps that model ahead of inherited `AI_MODEL`.

No wizard step probes chat completions, App authentication, GitHub merge
permissions, or a live internet/search tool. The models request is the
only endpoint probe; doctor is offline. Internet true stores a future
preference only. Tests and review still occur during the configured task
run, and the human records AI-Eval and closes the issue afterwards.
