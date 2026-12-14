use crate::service::iot::start_iot_client;
use std::sync::Arc;

/// Printed to stderr on every `dump-devices` run, so stdout stays pure JSON.
const DUMP_DEVICES_WARNING: &str = "Names, rooms, ids and network details are blanked. \
Fields this tool does not know pass through unchanged, so read the output before posting it.";

#[derive(clap::Parser, Debug)]
pub struct UndocCommand {
    #[command(subcommand)]
    cmd: SubCommand,
}

#[derive(clap::Parser, Debug)]
#[allow(clippy::enum_variant_names)]
enum SubCommand {
    DumpOneClick {},
    ShowOneClick {},
    OneClick {
        name: String,
    },
    /// Dump the account API device list as raw JSON, with private data blanked.
    ///
    /// This is the capture path for devices the Platform API does not
    /// return (eg: H7180, <https://github.com/wez/govee2mqtt/issues/173>):
    /// the typed parse drops fields it does not model, so this prints the
    /// raw response instead, with embedded JSON strings expanded for
    /// readability.
    ///
    /// Blanked: the IoT topic, secret code and tokens, the Wi-Fi network
    /// name, MAC addresses, device ids (the `device` string and the numeric
    /// `deviceId`), BLE names, every device, sub-device and room name (any
    /// key that is `name` or ends in `Name`), and room ids (`groupId`). A
    /// blanked id or name is shown as a numbered placeholder, the same
    /// number for the same text, so entries can still be matched up. An
    /// embedded JSON string that does not parse is withheld whole.
    ///
    /// Everything else passes through, including fields this tool does not
    /// know, so look the output over before posting it publicly. The same
    /// warning is printed to stderr on each run; stdout is the JSON only.
    DumpDevices {
        /// Only show devices with this SKU (eg: H7180), in any letter case.
        /// The room list is left out too.
        #[arg(long)]
        sku: Option<String>,
    },
    /// Test-only login probe. Emits only a redacted, machine-readable outcome.
    ///
    /// The name is pinned rather than derived. scripts/live_2fa.py invokes it
    /// as a literal string, so the two are a cross-language contract; leaving
    /// it to heck's word-splitting would make that contract depend on a
    /// transitive dependency's casing rules. Asserted by the test below.
    #[cfg(feature = "live-2fa-test")]
    #[command(name = "live2fa-login")]
    Live2faLogin {},
}

impl UndocCommand {
    pub async fn run(&self, args: &crate::Args) -> anyhow::Result<()> {
        match &self.cmd {
            SubCommand::DumpOneClick {} => {
                let client = args.undoc_args.api_client()?;
                let res = client.get_saved_one_click_shortcuts().await?;

                println!("{res:#?}");
            }
            SubCommand::ShowOneClick {} => {
                let client = args.undoc_args.api_client()?;
                let items = client.parse_one_clicks().await?;
                println!("{items:#?}");
            }
            SubCommand::DumpDevices { sku } => {
                eprintln!("{DUMP_DEVICES_WARNING}");
                let client = args.undoc_args.api_client()?;
                let acct = client.login_account_cached().await?;
                let raw = client.get_device_list_raw(&acct.token).await?;
                let dump = crate::undoc_api::build_device_list_dump(raw, sku.as_deref());

                if let Some(sku) = sku {
                    if dump.device_count == 0 {
                        eprintln!("No device with SKU {sku} in the account; the dump is empty.");
                    }
                }

                println!("{}", serde_json::to_string_pretty(&dump.json)?);
            }
            SubCommand::OneClick { name } => {
                let client = args.undoc_args.api_client()?;
                let items = client.parse_one_clicks().await?;
                let item = items
                    .iter()
                    .find(|item| &item.name == name)
                    .ok_or_else(|| anyhow::anyhow!("didn't find item {name}"))?;

                let state = Arc::new(crate::service::state::State::new());
                start_iot_client(&args.undoc_args, state.clone(), None).await?;
                let iot = state.get_iot_client().await.expect("just started iot");

                iot.activate_one_click(item).await?;
            }
            #[cfg(feature = "live-2fa-test")]
            SubCommand::Live2faLogin {} => {
                let client = args.undoc_args.api_client()?;
                match client.login_account().await {
                    Ok(_) => println!(r#"{{"schema":1,"outcome":"login_ok"}}"#),
                    Err(err) => {
                        if let Some((status, code_configured)) =
                            crate::undoc_api::classify_2fa_login_error(&err)
                        {
                            println!(
                                "{}",
                                serde_json::json!({
                                    "schema": 1,
                                    "outcome": "two_factor",
                                    "status": status,
                                    "code_configured": code_configured,
                                })
                            );
                        } else {
                            println!(r#"{{"schema":1,"outcome":"unexpected_error"}}"#);
                            anyhow::bail!(
                                "live 2FA probe failed; upstream details were intentionally redacted"
                            );
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(all(test, feature = "live-2fa-test"))]
mod test {
    use clap::CommandFactory;

    /// The probe's subcommand name is a contract between two languages:
    /// `scripts/live_2fa.py` spawns `undoc live2fa-login` as a literal string.
    /// Read the harness source rather than restating the name, so the two can
    /// never drift apart silently -- a rename on either side fails here.
    #[test]
    fn probe_subcommand_name_matches_the_harness_invocation() {
        let rendered: Vec<String> = super::UndocCommand::command()
            .get_subcommands()
            .map(|sub| sub.get_name().to_string())
            .collect();

        let harness =
            std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/live_2fa.py"))
                .expect("read the live 2FA harness");
        let invoked = harness
            .split_once(r#""undoc", ""#)
            .map(|(_, rest)| rest.split('"').next().expect("closing quote"))
            .expect("harness invokes a subcommand of `undoc`");

        assert!(
            rendered.iter().any(|name| name == invoked),
            "harness runs `undoc {invoked}` but clap renders {rendered:?}"
        );
    }
}
