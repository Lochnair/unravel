# Moving from sqm-autorate to unRAVEL

You can move straight from the original Lua sqm-autorate or from sqm-autorate-rust. Keep your SQM setup and use your old autorate settings to fill in a fresh unRAVEL configuration.

## Before switching

Back up your settings and any custom reflector list. On OpenWrt, look in `/etc/config/sqm-autorate` or `/etc/config/sqm-autorate-rust`, depending on which version you ran. If you ran the Rust version by hand, check for a TOML file such as `/etc/sqm-autorate-rust/config.toml`. Check your service wrapper for `SQMA_*` or `SQMA__*` environment settings too. Move any values you still use into the new config.

Stop the old autorate process and disable its service at boot before starting unRAVEL. On OpenWrt, run `stop` and `disable` on the old init script (`/etc/init.d/sqm-autorate` or `/etc/init.d/sqm-autorate-rust`). Leave SQM running.

## Copy your settings

Install `unravel` using the [README](README.md). On OpenWrt, you can enter your old settings in [LuCI](README.md#configure-in-luci) or edit the shipped [OpenWrt configuration](dist/openwrt/unravel.config). On other Linux routers, start with the [TOML example](dist/unravel.toml).

| What to carry over | OpenWrt | TOML |
| --- | --- | --- |
| Interface names, base rates and minimum percentages | `config instance 'wan'` | `[network]` |
| SQMA tuning from `advanced_settings`, such as `download_delay_ms` and `upload_delay_ms` | `config law` with `option type 'sqma'` | `[law.sqma]` |
| Log level and `suppress_statistics` | `config output` | `[output]` |
| Metrics collector settings from the Rust version | `config observability` | `[observability]` |
| `num_reflectors` | `config reflectors` | `[reflectors]` |

In UCI, keep `option instance 'wan'` in the sections that belong to that WAN. If you change the name on `config instance`, change those references too. For TOML, write numbers and booleans as values, for example `50000` and `true`. Write log levels and metrics protocols in lowercase, such as `warn` and `udp`.

If you exported baseline metrics, use `export_law_metrics` in place of `export_baseline_metrics`. Update dashboards that query `sqm_baseline` to use `unravel_law` with `law=sqma` and `series=baseline`.

## Carry over custom reflectors

If you used the default reflector list, use the one in the new example config. If you want to keep your own list, you can add one `config reflector` section per entry in UCI or one `[[reflectors.entries]]` table in TOML. Follow the entries in the examples.

For a longer list, convert your CSV to a JSON pool. Each entry needs an IP address and a protocol. Use `icmp-timestamps` for ICMP timestamps or `icmp-echo` for regular ping. For `irtt`, include the port. Here's a pool with both ICMP modes for one host.

```json
[
  {"protocol": "icmp-timestamps", "endpoint": "9.9.9.9"},
  {"protocol": "icmp-echo", "endpoint": "9.9.9.9"}
]
```

In UCI, put `list files '/etc/unravel/reflectors.json'` in the WAN's `config reflectors` section. In TOML, use `files = ["/etc/unravel/reflectors.json"]` under `[reflectors]`. unRAVEL uses the protocol on each entry and picks replacements from the configured reflectors, so you can leave out `measurement_type`, `reflector_list_file` and `peer_reselection_time`.

## Check it before shaping traffic

Try the new setup in dry run first. Turn on **Dry run** in the instance's **General** tab in LuCI, set `option dry_run '1'` in UCI or set `dry_run = true` at the top of the TOML file. Start it as shown in the [README](README.md) and check that it finds your shapers and gets replies from the reflectors. Once it's working, turn dry run off and apply the change in LuCI, reload the OpenWrt service from the shell or restart the standalone process.

If you read the old CSV files from a script, point it at `/tmp/unravel/wan/stats.csv` and `/tmp/unravel/wan/speedhist.csv` (substitute your instance name). Set `folder` in the output section if you want a different parent directory.
