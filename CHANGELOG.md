# Changelog

## Unreleased

- The binary is about 95 KiB smaller, about 37 KiB once compressed. `--config-schema` now prints a JSON Schema subset: types and choices for the built-in settings, plus the title, unit, default and bounds of each option a script declares. It no longer includes defaults or descriptions for the built-in settings.
- A script law's `describe` now accepts an empty table, such as `x = {}` or `properties = {}`. These were rejected before.

## 0.7.0-r2 (OpenWrt)

- Run `/etc/init.d/unravel check` to validate the committed UCI configuration without applying it. [Feed commit](https://github.com/Lochnair/openwrt-feeds/commit/623b98d)

## 0.7.0

- You can now use IRTT or ICMP timestamp reflectors alongside ICMP echo reflectors. List the targets in your config or in a JSON file. If you used a CSV list or reflector discovery, see the [migration guide](MIGRATION.md#carry-over-custom-reflectors).
- The daemon reads a typed JSON or TOML config and can output a JSON Schema for it. On OpenWrt you still edit UCI, and the init script converts it to JSON before starting the daemon.
- On OpenWrt, ubus can now show recent rates and delay, including the delay the law sees, as well as the current reflectors. [ubus reference](docs/ubus.md)
- Added Debian, RPM and Alpine packages alongside the Linux tarballs. [Releases](https://github.com/Lochnair/unravel/releases)

The OpenWrt feed carried the configuration and reflector changes first in [`0.7.0_pre1`](https://github.com/Lochnair/openwrt-feeds/commit/79d34a2).

## 0.6.0-rc1

- Run a separate instance for each WAN. On OpenWrt you can query each instance's status over ubus.
- You can write a rate control law in Lua. There's an experimental cake-autorate law in [`dist/laws/cake.lua`](dist/laws/cake.lua).
- The reflector manager looks for replacements in the background and handles changes to the measurement reference. The runtime also tells the law when the local clock steps.
- SQMA can keep its safe-rate history across restarts. [Changes](https://github.com/Lochnair/unravel/compare/5a13d29...v0.6.0-rc1)

## 0.5.0-rc1 (untagged, OpenWrt `0.5.0_rc1`)

- Renamed `sqm-autorate-rust` to `unravel` and moved probing and the worker tasks to Tokio.
- Added IRTT support and reflector selection based on the available measurement protocols.
- You can shape upload or download on its own. [Feed commit](https://github.com/Lochnair/openwrt-feeds/commit/c65333c)

## 0.4.1

- Fixed MIPS builds by using a 32-bit counter for dropped metrics. Later OpenWrt package revisions updated the build dependencies and packaging. [Changes](https://github.com/Lochnair/unravel/compare/v0.4.0...v0.4.1)

## 0.4.0

- Added dry-run mode so you can see what rates the controller would set without changing CAKE.
- Added InfluxDB line protocol output for delay, rates, load and reflector selection.
- Workers now shut down cleanly when you stop the daemon. [Changes](https://github.com/Lochnair/unravel/compare/v0.3.0...v0.4.0)

## 0.3.0

- Made probe timing and reflector reselection configurable. The controller can fall back to the minimum rates when it loses measurements.
- Updated ICMP and netlink handling. The OpenWrt package now builds with UCI support. [Tag](https://github.com/Lochnair/unravel/tree/v0.3.0)

## 0.2.0 (untagged)

- Moved to Rust 2024, updated dependencies, and added automated linting and dependency scans. [Version bump](https://github.com/Lochnair/unravel/commit/e70451a)

## 0.1

- First OpenWrt package for `sqm-autorate-rust`. It used traffic load and ICMP delay to adjust CAKE's upload and download rates. [Feed commit](https://github.com/Lochnair/openwrt-feeds/commit/93861f1)
