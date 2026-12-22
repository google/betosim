// Copyright 2023-2025 The Android Open Source Project
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::env;

use ap_actor::WifiMode as ApWifiMode;
use clap::Parser;
use netsim_secret::Secret;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Parser, Default, Serialize)]
pub struct Args {
    /// File descriptor start up info proto
    #[arg(short = 's', long, alias = "fd_startup_str")]
    pub fd_startup_str: Option<String>,

    /// Enables connector mode to forward packets to another instance.
    #[arg(short, long, alias = "connector_instance", visible_alias = "connector_instance_num")]
    pub connector_instance: Option<u16>,

    /// Netsimd instance number
    #[arg(short, long, visible_alias = "instance_num")]
    pub instance: Option<u16>,

    /// Set whether log messages go to stderr instead of logfiles
    #[arg(short, long)]
    pub logtostderr: bool,

    /// Enable development mode. This will include additional features
    #[arg(short, long)]
    pub dev: bool,

    /// Disable grpc server for CLI
    #[arg(long, alias = "no_cli_ui")]
    pub no_cli_ui: bool,

    /// Disable web server
    /// No-op: no web UI is currently implemented
    #[arg(long, alias = "no_web_ui")]
    pub no_web_ui: bool,

    /// Redirect all TCP connections through the specified HTTP/HTTPS proxy.
    /// Can be one of the following:
    ///     `http://<server>:<port>`
    ///     `http://<username>:<password>@<server>:<port>`
    ///     (the 'http://' prefix can be omitted)
    /// Specify an empty string (`--http-proxy ""`) or `--no-http-proxy` to
    /// disable an ambient `http_proxy` environment variable.
    #[arg(long, verbatim_doc_comment, overrides_with("no_http_proxy"))]
    #[cfg_attr(not(feature = "cuttlefish"), arg(env = "http_proxy", hide_env_values = true))]
    #[serde(serialize_with = "Secret::serialize_option_redacted")]
    pub http_proxy: Option<Secret<String>>,

    /// Disable HTTP/HTTPS proxy, ignoring any ambient `http_proxy`
    /// environment variable.
    #[arg(long, alias = "no_http_proxy", overrides_with("http_proxy"))]
    pub no_http_proxy: bool,

    /// Disable netsimd from shutting down automatically.
    /// WARNING: This flag is for development purpose. netsimd will not shutdown
    /// without SIGKILL.
    #[arg(long, alias = "no_shutdown")]
    pub no_shutdown: bool,

    /// Set the idle shutdown timeout in milliseconds.
    #[arg(long, alias = "idle-shutdown-timeout")]
    pub idle_shutdown_timeout: Option<u64>,

    /// Set the startup timeout in milliseconds.
    #[arg(long, alias = "startup-timeout")]
    pub startup_timeout: Option<u64>,

    /// Enable packet capture
    #[arg(long)]
    pub pcap: bool,

    /// Disable Address Reuse for Bluetooth test model
    #[arg(long, alias = "disable_address_reuse")]
    pub disable_address_reuse: bool,

    /// Entering Verbose mode
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Print Netsimd version information
    #[arg(long)]
    pub version: bool,

    /// gRPC port for the netsim service. Overrides env var NETSIM_GRPC_PORT
    #[arg(long, alias = "grpc_port")]
    pub grpc_port: Option<u16>,

    /// Unix Domain Socket path for the netsim gRPC service.
    #[cfg(unix)]
    #[arg(long, alias = "grpc_uds_path")]
    pub grpc_uds_path: Option<String>,

    /// Temporary compatibility Unix Domain Socket path for legacy
    /// `casimir_rf.sock` test usage (same-UID peers only; must be unique per
    /// instance and not shared with standalone Casimir).
    // TODO(b/589934476): Remove once legacy `casimir_rf.sock` callers migrate
    // off raw RF framing.
    #[cfg(unix)]
    #[arg(long, alias = "casimir_rf_path")]
    pub casimir_rf_path: Option<String>,

    /// HTTP port serving the /v1 API. Overrides env var NETSIM_HTTP_PORT
    #[arg(long, alias = "http_port")]
    pub http_port: Option<u16>,

    /// HCI port for the raw TCP socket. Overrides env var NETSIM_HCI_PORT
    #[arg(long, alias = "hci_port")]
    pub hci_port: Option<u16>,

    /// TCP port for the packet stream service. Overrides env var
    /// NETSIM_TCP_PORT
    #[arg(long, alias = "tcp_port")]
    pub tcp_port: Option<u16>,

    /// WebSocket port for the web UI. Overrides env var NETSIM_WS_PORT
    #[arg(long)]
    pub ws_port: Option<u16>,

    /// Rootcanal legacy control port for the TCP socket
    #[arg(long, alias = "test_port")]
    #[cfg(feature = "cuttlefish")]
    pub test_port: Option<u16>,

    /// DNS server for the host
    #[arg(long, alias = "host-dns")]
    pub host_dns: Option<String>,

    /// Forward mDNS packets from host to guest Wi-Fi medium
    #[arg(long)]
    pub forward_host_mdns: bool,

    /// Start with test beacons
    #[arg(long, alias = "test_beacons", overrides_with("no_test_beacons"))]
    pub test_beacons: bool,

    /// Do not start with test beacons
    #[arg(long, alias = "no_test_beacons", overrides_with("test_beacons"))]
    pub no_test_beacons: bool,

    /// Enable pure Rust Slirp native backend
    #[arg(
        long,
        alias = "slirp_native",
        alias = "native_slirp",
        alias = "native-slirp",
        overrides_with("no_slirp_native")
    )]
    pub slirp_native: bool,

    /// Disable pure Rust Slirp native backend (use legacy C libslirp FFI)
    #[arg(
        long,
        alias = "no_slirp_native",
        alias = "no_native_slirp",
        alias = "no-native-slirp",
        overrides_with("slirp_native")
    )]
    pub no_slirp_native: bool,

    /// Set the initial SSID for the default Access Point (defaults to
    /// 'AndroidWifi')
    #[command(flatten)]
    #[serde(flatten)]
    pub wifi: WifiConfig,
}

#[derive(Debug, Default, Clone, clap::Args, Serialize)]
pub struct WifiConfig {
    /// Set the initial SSID for the default Access Point (defaults to
    /// 'AndroidWifi')
    #[arg(long, alias = "wifi-ssid", help_heading = "WiFi Settings")]
    pub wifi_ssid: Option<String>,

    /// Set the WPA passphrase for the default Access Point (optional)
    #[arg(long, alias = "wifi-password", help_heading = "WiFi Settings")]
    #[serde(serialize_with = "Secret::serialize_option_redacted")]
    pub wifi_password: Option<Secret<String>>,

    /// Set the initial radio channel for the default Access Point (defaults to
    /// 11)
    #[arg(long, alias = "wifi-channel", help_heading = "WiFi Settings")]
    pub wifi_channel: Option<u8>,

    /// Set the beacon interval in TU for the default Access Point (defaults to
    /// 100)
    #[arg(long, alias = "wifi-beacon-interval", help_heading = "WiFi Settings")]
    pub wifi_beacon_interval: Option<u16>,

    /// Set the 802.11 mode for the default Access Point (defaults to "g")
    #[arg(long, alias = "wifi-mode", value_enum, help_heading = "WiFi Settings")]
    pub wifi_mode: Option<ClapWifiMode>,

    /// Use a specific TAP interface (e.g. cvd-etap-01) or a pattern (e.g.
    /// cvd-etap-%02d).
    #[arg(long, alias = "wifi-tap", help_heading = "WiFi Settings")]
    #[cfg(target_os = "linux")]
    pub wifi_tap: Option<String>,

    /// Use the standard Cuttlefish TAP pool (cvd-etap-06..10).
    /// Equivalent to --wifi-tap "cvd-etap-%02d".
    #[arg(long, alias = "wifi-cvd-tap", help_heading = "WiFi Settings")]
    #[cfg(target_os = "linux")]
    pub wifi_cvd_tap: bool,
}

impl WifiConfig {
    /// Resolves the effective Linux TAP interface name or pool pattern,
    /// prioritizing `--wifi-tap` over `--wifi-cvd-tap`.
    #[must_use]
    pub(crate) fn resolved_tap(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        {
            if let Some(tap) = &self.wifi_tap {
                return Some(tap.clone());
            }
            if self.wifi_cvd_tap {
                return Some("cvd-etap-%02d".to_string());
            }
            None
        }
        #[cfg(not(target_os = "linux"))]
        {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, clap::ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClapWifiMode {
    A,
    B,
    G,
    N,
    Ac,
    Ax,
}

// We define a local WifiMode enum here to derive clap::ValueEnum,
// as the `ap-actor` crate should not depend on `clap` (UI concern).
// We then implement From to convert the CLI argument into the AP type.
impl From<ClapWifiMode> for ApWifiMode {
    fn from(mode: ClapWifiMode) -> Self {
        match mode {
            ClapWifiMode::A => Self::A,
            ClapWifiMode::B => Self::B,
            ClapWifiMode::G => Self::G,
            ClapWifiMode::N => Self::N,
            ClapWifiMode::Ac => Self::Ac,
            ClapWifiMode::Ax => Self::Ax,
        }
    }
}

impl Args {
    // Return the command line args along with any NETSIM_ARGS from
    // the environment.
    pub(crate) fn parse() -> Args {
        let netsim_args = env::var("NETSIM_ARGS").ok();
        Self::parse_from_with_env(env::args(), netsim_args.as_deref())
    }

    /// Parses CLI arguments along with an optional `NETSIM_ARGS` environment
    /// string appended after the CLI arguments.
    pub fn parse_from_with_env<I, T>(itr: I, netsim_args: Option<&str>) -> Args
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let mut args: Vec<std::ffi::OsString> = itr.into_iter().map(Into::into).collect();
        // This simple split WILL FAIL on quoted values like: --host "my custom
        // host"
        if let Some(env_str) = netsim_args {
            args.extend(env_str.split_whitespace().map(std::ffi::OsString::from));
        }
        Self::parse_from_with_ambient_proxy(args)
    }

    /// Parses CLI arguments and validates any `http_proxy` value inherited from
    /// the ambient `http_proxy` environment variable (as opposed to an explicit
    /// `--http-proxy` CLI flag).
    pub fn parse_from_with_ambient_proxy<I, T>(itr: I) -> Args
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let args: Vec<std::ffi::OsString> = itr.into_iter().map(Into::into).collect();
        let explicit_http_proxy = args.iter().any(|arg| {
            let s = arg.to_string_lossy();
            s == "--http-proxy" || s.starts_with("--http-proxy=")
        });
        let mut parsed = Args::parse_from(args);
        parsed.sanitize();
        if !explicit_http_proxy {
            parsed.validate_ambient_http_proxy();
        }
        parsed
    }

    /// Sanitizes parsed arguments, trimming whitespace and treating empty
    /// strings (e.g. `--http-proxy ""`) or `--no-http-proxy` as `None`.
    pub fn sanitize(&mut self) {
        if self.no_http_proxy {
            self.http_proxy = None;
            return;
        }
        if let Some(proxy) = self.http_proxy.take() {
            let trimmed = proxy.expose_secret().trim();
            if !trimmed.is_empty() {
                self.http_proxy = Some(Secret::new(trimmed.to_string()));
            }
        }
    }

    /// Validates an ambient `http_proxy` configuration, clearing it if it
    /// points to a loopback address (`127.0.0.0/8`, `localhost`, `[::1]`) that
    /// is unreachable in the current network namespace.
    pub fn validate_ambient_http_proxy(&mut self) {
        self.http_proxy = slirp_actor::validate_ambient_http_proxy(self.http_proxy.take());
    }

    /// Formats only non-default CLI arguments as a single-line summary for
    /// startup logging. `Secret` fields print as `<redacted>`.
    #[must_use]
    pub(crate) fn format_for_log(&self) -> String {
        let (Ok(Value::Object(map)), Ok(Value::Object(default_map))) =
            (serde_json::to_value(self), serde_json::to_value(Self::default()))
        else {
            return "Args { <unavailable> }".to_string();
        };
        let mut entries: Vec<(String, Value)> =
            map.into_iter().filter(|(key, val)| default_map.get(key) != Some(val)).collect();
        if entries.is_empty() {
            return "Args {}".to_string();
        }
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
        let parts: Vec<String> =
            entries.into_iter().map(|(key, val)| format!("{key}: {val}")).collect();
        format!("Args {{ {} }}", parts.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Args {
        fn exposed_proxy(&self) -> Option<&str> {
            self.http_proxy.as_ref().map(|proxy| proxy.expose_secret().as_str())
        }
    }

    #[test]
    fn test_empty_http_proxy_cleared() {
        let mut args =
            Args { http_proxy: Some(Secret::new("   ".to_string())), ..Default::default() };
        args.sanitize();
        assert!(args.http_proxy.is_none());
    }

    #[test]
    fn test_whitespace_http_proxy_trimmed() {
        let mut args = Args {
            http_proxy: Some(Secret::new("  http://proxy.example.com:8080  ".to_string())),
            ..Default::default()
        };
        args.sanitize();
        assert_eq!(args.exposed_proxy(), Some("http://proxy.example.com:8080"));
    }

    #[test]
    fn test_http_proxy_empty_cli_flag_clears_proxy() {
        let mut args = Args::parse_from(["netsimd", "--http-proxy", ""]);
        args.sanitize();
        assert!(args.http_proxy.is_none());
    }

    #[test]
    fn test_no_http_proxy_flag_clears_proxy() {
        let mut args = Args {
            http_proxy: Some(Secret::new("http://127.0.0.1:8080".to_string())),
            no_http_proxy: true,
            ..Default::default()
        };
        args.sanitize();
        assert!(args.http_proxy.is_none());

        let parsed = Args::parse_from_with_ambient_proxy(["netsimd", "--no-http-proxy"]);
        assert!(parsed.no_http_proxy);
        assert!(parsed.http_proxy.is_none());
    }

    #[test]
    fn test_unreachable_ambient_loopback_http_proxy_cleared() {
        let reserved = common::util::net::ReservedClosedPort::try_new().unwrap();
        let closed_port = reserved.port();

        let mut args = Args {
            http_proxy: Some(Secret::new(format!("http://127.0.0.1:{closed_port}"))),
            ..Default::default()
        };
        args.sanitize();
        args.validate_ambient_http_proxy();
        drop(reserved);
        assert!(args.http_proxy.is_none());
    }

    #[test]
    fn test_reachable_ambient_loopback_http_proxy_preserved() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open_port = listener.local_addr().unwrap().port();
        let proxy = format!("http://127.0.0.1:{open_port}");

        let mut args = Args { http_proxy: Some(Secret::new(proxy.clone())), ..Default::default() };
        args.sanitize();
        args.validate_ambient_http_proxy();
        assert_eq!(args.exposed_proxy(), Some(proxy.as_str()));
    }

    #[test]
    fn test_explicit_loopback_http_proxy_flag_not_cleared_by_ambient_check() {
        let reserved = common::util::net::ReservedClosedPort::try_new().unwrap();
        let closed_port = reserved.port();

        let proxy = format!("http://127.0.0.1:{closed_port}");
        let parsed = Args::parse_from_with_ambient_proxy(["netsimd", "--http-proxy", &proxy]);
        drop(reserved);
        assert_eq!(parsed.exposed_proxy(), Some(proxy.as_str()));
    }

    #[test]
    fn test_none_http_proxy_stays_none() {
        let mut args = Args { http_proxy: None, ..Default::default() };
        args.sanitize();
        assert!(args.http_proxy.is_none());
    }

    #[test]
    fn test_http_proxy_valid_flag_trimmed() {
        let mut args =
            Args::parse_from(["netsimd", "--http-proxy", "  http://proxy.example.com:8080  "]);
        args.sanitize();
        assert_eq!(args.exposed_proxy(), Some("http://proxy.example.com:8080"));
    }

    #[test]
    fn test_wifi_config_resolved_tap_precedence() {
        let config_default = WifiConfig::default();
        #[cfg(target_os = "linux")]
        {
            assert_eq!(config_default.resolved_tap(), None);

            let config_cvd = WifiConfig { wifi_cvd_tap: true, ..Default::default() };
            assert_eq!(config_cvd.resolved_tap(), Some("cvd-etap-%02d".to_string()));

            let config_both = WifiConfig {
                wifi_tap: Some("tap-custom".to_string()),
                wifi_cvd_tap: true,
                ..Default::default()
            };
            assert_eq!(config_both.resolved_tap(), Some("tap-custom".to_string()));
        }
        #[cfg(not(target_os = "linux"))]
        {
            assert_eq!(config_default.resolved_tap(), None);
        }
    }

    #[test]
    fn test_format_for_log_defaults_only() {
        assert_eq!(Args::default().format_for_log(), "Args {}");
    }

    #[test]
    fn test_parse_from_no_flags_matches_default() {
        let mut parsed = Args::parse_from(["netsimd"]);
        parsed.http_proxy = None;
        assert_eq!(parsed.format_for_log(), "Args {}");
    }

    #[test]
    fn test_format_for_log_non_default_cli_flags() {
        let mut args = Args::parse_from(["netsimd", "--logtostderr", "--instance", "7", "--dev"]);
        args.http_proxy = None;
        assert_eq!(args.format_for_log(), "Args { dev: true, instance: 7, logtostderr: true }");
    }

    #[test]
    fn test_format_for_log_redacts_wifi_password() {
        let mut args = Args::parse_from([
            "netsimd",
            "--wifi-ssid",
            "OfficeAp",
            "--wifi-password",
            "s3cr3tPass",
            "--wifi-mode",
            "ac",
        ]);
        args.http_proxy = None;
        let formatted = args.format_for_log();
        assert_eq!(
            formatted,
            r#"Args { wifi_mode: "ac", wifi_password: "<redacted>", wifi_ssid: "OfficeAp" }"#
        );
        assert!(!formatted.contains("s3cr3tPass"));
        assert!(!serde_json::to_string(&args).unwrap().contains("s3cr3tPass"));
    }

    #[test]
    fn test_format_for_log_redacts_http_proxy() {
        let args = Args::parse_from([
            "netsimd",
            "--http-proxy",
            "http://user:password@proxy.example.com:8080",
        ]);

        assert_eq!(args.format_for_log(), r#"Args { http_proxy: "<redacted>" }"#);
    }

    #[test]
    #[cfg(not(feature = "cuttlefish"))]
    fn test_help_hides_http_proxy_env_value() {
        use clap::CommandFactory;

        let command = Args::command();
        let http_proxy = command.get_arguments().find(|arg| arg.get_id() == "http_proxy").unwrap();
        assert!(http_proxy.is_hide_env_values_set());
    }

    #[test]
    fn test_format_for_log_escapes_multiline_strings_to_single_line() {
        let args = Args {
            fd_startup_str: Some("{\n  \"devices\": []\n}".to_string()),
            ..Default::default()
        };
        let formatted = args.format_for_log();
        assert!(!formatted.contains('\n'));
        assert!(formatted.contains(r#"fd_startup_str: "{\n  \"devices\": []\n}""#));
    }

    #[test]
    fn test_parse_from_with_env_none_or_whitespace_preserves_cli_args() {
        let parsed_none =
            Args::parse_from_with_env(["netsimd", "--no-http-proxy", "--instance", "3"], None);
        assert_eq!(parsed_none.instance, Some(3));
        assert!(!parsed_none.logtostderr);

        let parsed_blank = Args::parse_from_with_env(
            ["netsimd", "--no-http-proxy", "--instance", "3"],
            Some("   \t\n  "),
        );
        assert_eq!(parsed_blank.instance, Some(3));
        assert!(!parsed_blank.logtostderr);
    }

    #[test]
    fn test_parse_from_with_env_splits_whitespace_and_appends_after_cli_args() {
        let parsed = Args::parse_from_with_env(
            ["netsimd", "--no-http-proxy", "--test-beacons"],
            Some("  --logtostderr\t--instance 5\n--no-test-beacons  "),
        );
        assert!(parsed.logtostderr);
        assert_eq!(parsed.instance, Some(5));
        assert!(!parsed.test_beacons);
        assert!(parsed.no_test_beacons);

        let sanitized = Args::parse_from_with_env(
            ["netsimd", "--http-proxy", "http://127.0.0.1:8080"],
            Some("--no-http-proxy"),
        );
        assert!(sanitized.no_http_proxy);
        assert!(sanitized.http_proxy.is_none());
    }

    #[test]
    fn test_parse_from_with_env_redacts_wifi_password_in_format_for_log() {
        let parsed = Args::parse_from_with_env(
            ["netsimd", "--no-http-proxy"],
            Some("--wifi-ssid OfficeAp --wifi-password s3cr3tPass"),
        );
        assert_eq!(parsed.wifi.wifi_ssid.as_deref(), Some("OfficeAp"));
        assert_eq!(
            parsed.wifi.wifi_password.as_ref().map(Secret::expose_secret).map(String::as_str),
            Some("s3cr3tPass")
        );

        let formatted = parsed.format_for_log();
        assert!(formatted.contains(r#"wifi_password: "<redacted>""#));
        assert!(!formatted.contains("s3cr3tPass"));
    }

    #[test]
    fn test_clap_wifi_mode_converts_all_variants_to_ap_wifi_mode() {
        let cases = [
            (ClapWifiMode::A, ApWifiMode::A),
            (ClapWifiMode::B, ApWifiMode::B),
            (ClapWifiMode::G, ApWifiMode::G),
            (ClapWifiMode::N, ApWifiMode::N),
            (ClapWifiMode::Ac, ApWifiMode::Ac),
            (ClapWifiMode::Ax, ApWifiMode::Ax),
        ];
        for (cli_mode, expected) in cases {
            assert_eq!(ApWifiMode::from(cli_mode), expected);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_casimir_rf_path_flag_parsing() {
        let parse = |a: &[&str]| Args::parse_from(a).casimir_rf_path;
        assert_eq!(parse(&["netsimd"]), None);
        assert_eq!(parse(&["netsimd", "--casimir-rf-path", "/a.sock"]).as_deref(), Some("/a.sock"));
        assert_eq!(parse(&["netsimd", "--casimir_rf_path", "/b.sock"]).as_deref(), Some("/b.sock"));
    }
}
