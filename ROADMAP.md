# Roadmap

What is planned for this fork and what is known to be broken. Items move up as they
are worked on. PRs and ideas are welcome: [open an issue](https://github.com/florianhorner/govee2mqtt-extended/issues).

---

## Known issues

User-visible problems with a workaround where one exists.

- The bridge remembers which discovery configs it published only while it runs. Controls
  that disappear while the add-on is stopped, or that Govee drops while the add-on waits
  for a second device list to confirm the removal and the add-on restarts, stay in Home
  Assistant and have to be deleted there. The fix is to keep the list of published
  configs across restarts and clear the ones the bridge no longer creates.
- If the scene lookup fails while the add-on starts or Home Assistant restarts, the scene
  select is not announced until scenes load again, and a light or appliance nightlight is
  announced without effects for that time. One-click scenes whose lookup fails then are
  only announced once a later lookup succeeds. That is tried when the Govee account or its
  IoT connection recovers and at the next registration (Purge Caches, a restart or an MQTT
  reconnect); nothing refreshes them in between. The fix is to keep the last published
  configs and resend them on registration.
- A control is removed from Home Assistant once two Govee device lists in a row leave
  it out, which still loses its customisations if Govee drops it for longer by mistake.
  Devices without an API-key device list, and one-click scenes, are still removed after
  one list. While a control is pending removal, the command gate refuses it although
  Home Assistant still shows it; the gate could also accept topics the registry still
  has published.
- After a command, a fan, purifier or humidifier card can keep its old value until the
  next regular poll when the cloud lags past the second read, a read fails, the first
  read sees an unrelated change, or a second command within about 5 seconds skips its
  read. The fix is to re-read until the commanded field changes or a deadline passes.
- When an H7124 is switched off outside the bridge, AWS IoT reports the master power but
  not the nightlight, so the nightlight keeps its last cloud state and scene until the
  next cloud poll. On models whose master power also switches the nightlight, an IoT
  power change should mark the nightlight off or trigger an early poll.
- A work-mode number whose listed values have a gap still offers the missing value,
  which the bridge refuses with only a log line. Such modes would fit a select better
  than a slider.
- With `disable_effects` set, or an `allowed_effects` list that leaves out every Music
  effect, the Music Sensitivity slider still appears although no music effect can be
  picked from the effect list. The entity should follow the resolved effect list, keeping
  in mind that the scene next and previous buttons bypass that filter.
- Dehumidifiers with a nightlight get a light entity carrying the dehumidifier's own name.
  On humidifiers, fans and purifiers that light is named Night Light. Adding the
  dehumidifier type fixes it; entity ids stay the same, but the display name changes for
  existing users.
- The MQTT, API and LAN badges in the web UI show whether a connection or data source was
  set up, not whether it is live right now. A dropped broker or an unreachable LAN device
  still shows as connected. Either rename the badges to what they measure or track
  last-seen freshness.

## Next

Small, scoped changes that would be accepted as PRs.

- When LAN and IoT state carry the same timestamp, the bridge picks the IoT state only
  because it was added last, which is why `lan_carry_over_preserves_iot_mode_observation_time`
  fails occasionally. A deterministic tie-break (LAN, then HTTP, then IoT) with injected
  timestamps fixes both the test and the behaviour.
- CI no longer parses `addon/config.yaml` beyond the version format since the move to
  Home Assistant's composable build actions. A typo in `image`, `arch` or the options
  schema only shows up in Supervisor. A small CI check or an add-on linter would catch it
  before a release.
- Workflow files under `.github/workflows` are not linted, so a syntax or expression
  mistake only shows up after a push, and the release path only runs on a real tag.
  Adding actionlint to pre-commit or CI catches these earlier; the existing shellcheck
  findings in `build.yml` need fixing or baselining first.
- The live two-factor test probe reports the same outcome when the request for a
  verification e-mail fails and when the e-mail was sent, so a failed send only surfaces
  later as a mailbox timeout. A separate outcome would make failures easier to diagnose.
  It changes the probe's documented output, so the validator and `docs/LIVE_2FA_TEST.md`
  change with it.

## Later

Larger changes, not committed to.

- When a device's capabilities change, several concurrent callers can each decide the
  scene catalog needs a refresh and send duplicate requests to Govee. A per-device refresh
  guard with a double-checked cache read would collapse them into one call. It sits next
  to the device state notification path, so it needs careful lock ordering and
  concurrency tests.
- The add-on image copies the `govee` binary out of the separately published
  `govee2mqtt` image instead of building from the tagged source. Building both from one
  path would make a release reproducible from its tag alone. The hard part is getting the
  cross-compiled binaries from the build job into the Home Assistant image build.
- This fork moved its add-on build to Home Assistant's composable build actions after the
  old builder stopped verifying base images. Upstream still uses the old builder, so
  offering the same change there would help upstream and shrink this fork's diff.
- Rebase on upstream from time to time to pick up dependency updates and new device
  support.
- Additional device support as community requests come in.

## Upstream tracker

Fixes and features submitted back to [wez/govee2mqtt](https://github.com/wez/govee2mqtt):

| What | Upstream status | Fork status |
|------|----------------|-------------|
| UTF-8 crash fix | [Merged via #606](https://github.com/wez/govee2mqtt/pull/606) | Included since 2026.03.16 |
| H60B0 (Uplighter) LAN support | [PR #629](https://github.com/wez/govee2mqtt/pull/629) closed unmerged | Included since 2026.03.22 |
| Panic hardening | [#617](https://github.com/wez/govee2mqtt/issues/617) filed | Included since 2026.03.22 |
| Exit code fix | [#618](https://github.com/wez/govee2mqtt/issues/618) filed | Included since 2026.03.22 |
| Scene quick-cycle | Fork-only (not submitted) | Included since 2026.03.26 |
| Fan and air purifier entities | Fork-only (not submitted) | Included since 2026.09.16 |
| Composable add-on build actions | Not submitted, see Later | Included since 2026.09.16 |

## Contributing

If you use Govee devices with Home Assistant and hit a bug or want a feature, this fork is
a good place to land it, especially when upstream review timelines are long. PRs welcome.
The bar is: `cargo build`, `cargo clippy -- -D warnings`, `cargo test`, `cargo fmt --check`
all pass, and `scripts/check_public_content.py --all` finds nothing. CI also runs a secret
scan and an editorial lint of the pull request body. See the
[public content rules](CONTRIBUTING.md#public-content) before pasting logs or evidence.
