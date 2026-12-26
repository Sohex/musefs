//! Command lines as they are read with no `MUSEFS_*` variable set, whatever the shell that
//! runs the tests has.

use std::ffi::OsString;

fn without_env(cmd: clap::Command) -> clap::Command {
    cmd.mut_args(|arg| arg.env(None::<&'static str>))
        .mut_subcommands(without_env)
}

pub fn parse_from<C: clap::Parser>(
    args: impl IntoIterator<Item = impl Into<OsString> + Clone>,
) -> Result<C, clap::Error> {
    C::from_arg_matches_mut(&mut without_env(C::command()).try_get_matches_from(args)?)
}
