# GitHub App identity, passkeys and secure storage

This is the native Roster permission/identity boundary for
[FEATURE_SPEC.md](FEATURE_SPEC.md) sections 3, 5.1, 5.7 and 5.8. Roster
configures and verifies the GitHub App principal; it does not create a GitHub
App, collect a private key, or substitute human GitHub authentication.

## Default install and update setup

The installer and updater keep the reviewed contracts submodule pinned. The
first shell, doctor, update or identity command initializes a private,
machine-scoped `~/.roster/app-identity.json` with empty fields when absent.
The installer invokes `roster doctor`, so this default state is created during
normal installation. Updates preserve configured identity state and refresh the
contracts pin; they never overwrite an external private key.

The file stores only the App ID and an absolute external key path. It never
stores PEM contents, tokens, installation tokens or passwords. Environment
`GITHUB_APP_ID` plus `GITHUB_APP_PRIVATE_KEY_PATH` takes precedence as a pair;
Roster never mixes one environment field with a different machine field.

Interactive startup shows offline GitHub App readiness without the key path.
An incomplete pair points to `/identity status`. Missing configuration does
not prevent local work. If passkey verification is required, startup points to
`/passkey verify`; startup itself neither prompts nor authenticates.

## Commands

```text
roster identity status
roster identity setup --id ID --key PATH [--replace]
roster identity clear
roster auth app status
roster passkey status
roster passkey verify
roster vault secure

/identity status
/identity setup --id ID --key PATH [--replace]
/identity clear
/passkey status
/passkey verify
/passkey forget
/vault status
/vault secure
```

`setup` requires an existing regular single-link key outside the repository and
installation checkout, bounded to 64 KiB. `--replace` is explicit. `clear`
removes only Roster's machine configuration; it preserves the external key.
Status is offline and distinguishes configured from authenticated. Actual
authentication uses the reviewed contracts SDK at App-required operations;
missing credentials fail closed without human fallback.

## Passkey and OS credential storage

| Platform | Credential store | Passkey verification |
| --- | --- | --- |
| Windows | Windows PasswordVault through PowerShell 5 WinRT | Windows Hello via `UserConsentVerifier`; explicit `/passkey verify` |
| macOS | Keychain through `security` | Optional absolute `ROSTER_PASSKEY_COMMAND` operator verifier |
| Linux | Secret Service through `secret-tool` when installed | Optional absolute `ROSTER_PASSKEY_COMMAND` operator verifier |

`/passkey status` is read-only and never prompts. `/passkey verify` requests
operator approval, then invokes the native verifier; success is process-local
and never stored as a permanent grant. A status result is not proof of user
presence. If a platform provider is unavailable, Roster reports it explicitly.
Windows console hosts use the available `UserConsentVerifier` API; desktop
hosts that require window interop can supply `ROSTER_PASSKEY_COMMAND`.
Verification waits at most 30 seconds and reports timeout or cancellation.
Windows Credential Locker roaming follows the user's Microsoft account policy;
Roster does not override it.

Set `ROSTER_REQUIRE_PASSKEY=true` to require verification before shell
identity setup/clear, vault set/get/migration, hidden credential entry,
permission and directory edits, accept-edits mode, reusable grants, fleet
changes and probes, and OpenShell changes. Until verified, approval menus
offer only deny and allow once. Existing grants are not deleted. `/passkey
forget`, starting verification again, or resuming another session clears
verification. Failed verification does not preserve a previous success.
`false` is the default. This option gates operator actions; it is not an OS
lock on files or a prompt on every model request.

## Vault and permission persistence

`roster vault set NAME` reads a secret from stdin; `roster vault get NAME`
refuses terminal stdout and must be piped. `/vault set NAME` and
`/auth token NAME` use hidden input. `/cancel` abandons an unfinished entry.
Roster commands are not stored as hidden values. Inline `/auth token NAME VALUE` is
refused, masked while typed, and omitted from shell history.
With verification required, standalone transfers need a terminal on the
nonsecret side (stdout for set, stdin for get) and verify each transfer.
`roster vault status` and `/vault status` report an entry count, key storage
and interrupted migration state without reading secret bodies or testing
provider availability. `/auth status` combines that vault summary with the
active model credential source, App readiness and passkey state. It does not
establish an authenticated GitHub session.

The existing vault encrypts values with AES-256-GCM and authenticates secret
names. `roster vault secure` or `/vault secure` moves the 32-byte master key
to the native OS credential store, verifies a round trip, records a bounded
provider marker bound to this vault directory and removes the adjacent `.key`.
It preserves encrypted entries. If both keys remain, retry `vault secure`.
If the provider is unavailable or loses the key, the vault fails closed; do not
clear the OS credential entry while encrypted vault data is still needed.

Permission rules and exact grants are owner-only, single-link JSON under
`~/.roster/permissions` or the canonical project `.roster/permissions`.
They contain action patterns and paths, not passwords or key contents. Managed
deny remains immutable; a credential-store grant never grants policy,
workflow, publication or OS elevation.

## Startup update warnings

Startup checks only the cached `origin/main` ref; it never fetches on shell
load. `/update --check` refreshes that ref explicitly. If cached `origin/main`
is ahead of the installed revision, the banner warns and points to `/update`.
After a successful native update, Roster records the installed Git revision
privately so a failed later build cannot make the source checkout look like the
running binary.

## Official references

- [GitHub App installation authentication](https://docs.github.com/en/apps/creating-github-apps/authenticating-with-a-github-app/authenticating-as-a-github-app-installation)
- [Windows PasswordVault](https://learn.microsoft.com/windows/uwp/security/credential-locker)
- [Windows Hello UserConsentVerifier](https://learn.microsoft.com/en-us/uwp/api/windows.security.credentials.ui.userconsentverifier?view=winrt-28000)
- [Apple Keychain Services](https://developer.apple.com/documentation/security/keychain-services)
- [freedesktop Secret Service](https://specifications.freedesktop.org/secret-service/latest/)
- [Yubico libfido2](https://developers.yubico.com/libfido2/)
