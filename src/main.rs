//! plainly: a language server that checks prose against plain-language rules. Code checks the
//! mechanical rules; a System One decision model judges the rest.

mod config;
mod judge;
mod position;
mod rules;
mod server;
#[cfg(test)]
mod testing;
mod text;

use std::process::ExitCode;

fn main() -> ExitCode {
    let (connection, io) = lsp_server::Connection::stdio();
    // On failure the stdin thread may still be blocked on a read, so only a clean stop joins it.
    let result = server::run(connection, judge::Endpoint::from_env())
        .and_then(|()| io.join().map_err(server::Error::from));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("plainly: {error}");
            ExitCode::FAILURE
        }
    }
}
