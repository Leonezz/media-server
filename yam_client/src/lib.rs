pub mod cli;
pub mod commands;
pub mod errors;
pub mod pipeline;
pub mod tap;
pub mod target;

use cli::{ClientCli, Command};
use errors::ClientResult;

pub async fn run(cli: ClientCli) -> ClientResult<()> {
    let global = cli.global;
    match cli.command {
        Command::Push(args) => commands::push::run(global, args).await,
        Command::Pull(args) => commands::pull::run(global, *args).await,
        Command::Pipe(args) => commands::pipe::run(global, args).await,
        Command::Matrix(args) => commands::matrix::run(global, args).await,
        Command::Turn(args) => commands::turn::run(global, args).await,
    }
}
