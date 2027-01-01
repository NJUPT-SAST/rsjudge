// SPDX-License-Identifier: Apache-2.0

use std::env::var_os;
use std::io::BufRead;
use std::path::PathBuf;

use rsjudge_utils::command::check_output;
use tokio::process::Command;
use tonic_prost_build::configure;

/// Generate Rust code from the proto files.
///
/// The build script uses `buf` to list all the proto files in the `proto`
/// directory and then compiles them using `tonic_build`.
///
/// `buf` is needed to run this build script.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let proto_out_dir = {
        let mut out_dir = PathBuf::from(var_os("OUT_DIR").unwrap());
        out_dir.push("proto");
        out_dir
    };

    let buf_ls_files =
        check_output(Command::new("buf").current_dir("proto").arg("ls-files")).await?;

    let protos = buf_ls_files
        .stdout
        .lines()
        .filter_map(|line| line.ok().filter(|s| !s.is_empty()));

    check_output(
        Command::new("buf")
            .args(["export", "proto", "-o"])
            .arg(&proto_out_dir),
    )
    .await?;

    let proto_files: Vec<_> = protos.map(|proto| proto_out_dir.join(proto)).collect();

    configure()
        .emit_rerun_if_changed(false)
        .bytes(".")
        .compile_protos(&proto_files, &[proto_out_dir])?;

    println!("cargo:rerun-if-changed=proto");

    Ok(())
}
