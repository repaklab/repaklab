use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use nusb::MaybeFuture;
use pakon_fx35::ids::DeviceState;
use pakon_fx35::ihex::Image;

#[derive(Parser)]
#[command(version, about = "Kodak Pakon F-X35 (F-135) film scanner tool")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List connected Pakon scanners and whether their firmware is loaded.
    List,
    /// Show which memory regions a firmware .hex file writes, and whether it is a known image.
    FwInfo { hex: PathBuf },
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::List => list(),
        Command::FwInfo { hex } => fw_info(&hex),
    }
}

fn list() -> Result<()> {
    let mut found = 0;
    for dev in nusb::list_devices().wait().context("enumerating USB devices")? {
        let Some(state) =
            DeviceState::classify(dev.vendor_id(), dev.product_id(), dev.device_version())
        else {
            continue;
        };
        found += 1;
        println!(
            "{:04x}:{:04x} rev {:04x}  bus {} port {:?}  driver {}",
            dev.vendor_id(),
            dev.product_id(),
            dev.device_version(),
            dev.bus_id(),
            dev.port_chain(),
            dev.driver().unwrap_or("-"),
        );
        println!("    {state:?}");
    }
    if found == 0 {
        println!("no Pakon scanner found");
    }
    Ok(())
}

fn fw_info(path: &PathBuf) -> Result<()> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let image = Image::parse(&text).with_context(|| format!("parsing {}", path.display()))?;
    println!("{image}");
    println!("digest {}", image.digest());
    match pakon_fx35::firmware::identify(&image) {
        Ok(k) => println!("known image: {} for bcdDevice {:04x} ({})", k.name, k.bcd_device, k.note),
        Err(e) => println!("{e}"),
    }
    Ok(())
}
