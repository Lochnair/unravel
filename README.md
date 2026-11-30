# unRAVEL

If your internet connection changes speed throughout the day, it can be hard to pick a good bandwidth setting for CAKE. Set it too high and latency goes up when the connection slows down. Set it too low and you leave bandwidth unused. unRAVEL watches traffic and measures delay to remote hosts (reflectors), then adjusts CAKE's upload and download rates as the link changes.

I started unRAVEL as a Rust port of [sqm-autorate](https://github.com/sqm-autorate/sqm-autorate). It runs on OpenWrt and other Linux routers with CAKE.

## Features

- Adjust upload, download or both, with separate rate limits for each direction.
- Use IRTT or ICMP timestamps to measure delay in each direction, with ICMP echo as a fallback. unRAVEL tries other reflectors in the background when the active ones stop working well.
- Run a separate instance for each WAN.
- Use the default SQMA rate controller or write your own in Lua. The [minimal example](examples/laws/minimal.lua) is a starting point, and there's an [experimental cake-autorate script](dist/laws/cake.lua).
- Check rates and delay over ubus on OpenWrt, save CSV statistics with SQMA or send metrics to an InfluxDB line protocol collector.

## Before you start

You'll need a Linux router with a root CAKE qdisc on each interface you want unRAVEL to control. On OpenWrt, set up CAKE through SQM first. Keep SQM running so it sets up the qdiscs and redirects download traffic to the IFB. Stop any other autorate service using those same qdiscs.

If you're coming from sqm-autorate or sqm-autorate-rust, see the [migration guide](MIGRATION.md).

## OpenWrt

On OpenWrt 25.12, add [my APK feed](https://openwrt.lochnair.net). Run these commands as root on the router.

```sh
. /etc/openwrt_release
wget -O /etc/apk/keys/lochnair-apk.pem https://openwrt.lochnair.net/keys/lochnair-apk.pem
echo "https://openwrt.lochnair.net/25.12/${DISTRIB_ARCH}/packages.adb" >> /etc/apk/repositories.d/customfeeds.list
apk update
```

If your OpenWrt release uses opkg, build the `unravel` package from the [package feed](https://github.com/Lochnair/openwrt-feeds) with a matching [OpenWrt SDK](https://openwrt.org/docs/guide-developer/toolchain/using_the_sdk) that has Rust support.

### Configure in LuCI

For most OpenWrt setups, I'd install `luci-app-unravel`. It pulls in `unravel` and lets you configure it from the web interface.

```sh
apk add luci-app-unravel
```

Open **Network → unRAVEL → Instances** and edit `wan`. Set the interfaces and base rates to match your SQM setup, then save and apply. Use **Status** to start the service, enable it at boot and check the rates and delay.

### Configure from the shell

On APK-based OpenWrt, install the daemon with `apk add unravel`. Edit `/etc/config/unravel`. The package starts you off with a [sample WAN configuration](dist/openwrt/unravel.config), including reflectors. Change the interface names and base rates to match your SQM setup, then start the service.

```sh
/etc/init.d/unravel start
/etc/init.d/unravel enable
ubus call unravel.wan status
```

Use `/etc/init.d/unravel reload` after editing the UCI configuration. If you made the changes with `uci set`, run `uci commit unravel` first. Restart the service if you edit a referenced reflector pool or Lua script in place.

## Other Linux routers

Download the archive for your router from [GitHub Releases](https://github.com/Lochnair/unravel/releases). There are builds for x86-64, 64-bit ARM and 32-bit ARMv7 with hardware floating point. Extract the archive, then run these commands from the extracted directory.

```sh
sudo install -m 755 unravel /usr/sbin/unravel
sudo mkdir -p /etc/unravel
sudo install -m 644 unravel.toml /etc/unravel/wan.toml
```

Edit the interfaces and base rates in `/etc/unravel/wan.toml`. Pass the instance name and config path when you check it and when you run it. Run the daemon as root so it can send probes and change CAKE's rates.

```sh
/usr/sbin/unravel --instance wan --config /etc/unravel/wan.toml --check-config
sudo /usr/sbin/unravel --instance wan --config /etc/unravel/wan.toml
```

JSON works in every build. The release binaries and default Cargo build also read TOML. Run `unravel --config-schema` for the settings and their defaults.

If you want to build from source, run `cargo build --release --locked` with a current stable Rust toolchain and a C compiler. The binary is at `target/release/unravel` and the [example configuration](dist/unravel.toml) is in `dist/`.

## Setting your rates

Use your usual SQM rates as the base rates, in kbit/s. unRAVEL can raise the shapers above those rates. If you want a ceiling, set `download_max_percent` or `upload_max_percent` to a percentage of the base rate (100 or higher). The minimum defaults to 20% of the base. To leave one direction alone, set its interface to `none`.

If you want to see what unRAVEL would do before letting it change your rates, set `option dry_run '1'` in the UCI instance or `dry_run = true` at the top of the TOML file. Leave CAKE running while you try it.

## License

[Mozilla Public License 2.0](LICENSE)
