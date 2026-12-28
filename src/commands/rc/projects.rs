use crate::{
    ExitCode,
    commands::{CmdResult, require_login},
    hub::rc_projects::Action,
};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    action: Action,
}

pub(super) fn run(args: Args) -> CmdResult {
    let result = require_login()?.rc_project(args.action)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(ExitCode::Ok)
}
