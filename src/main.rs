mod accounts;
mod activity;
mod agent;
mod automodel;
mod chat;
mod cli;
mod cloud;
mod config;
mod connectors;
mod diff;
mod engine;
mod epics;
mod failure;
mod flow;
mod github;
mod gitops;
mod helpers;
mod judge;
mod login;
mod machines;
mod mcp;
mod notify;
mod overlap;
mod procs;
mod projects;
mod pull;
mod refine;
mod remote;
mod review;
mod risk;
mod rules;
mod sandbox;
mod scenarios;
mod server;
mod split;
mod store;
mod sysmon;
mod update;
mod usage;

use clap::Parser;
use std::sync::atomic::Ordering;

#[cfg(unix)]
fn default_sigpipe() {
    // Behave like a normal Unix CLI when piped into `head` etc. (exit quietly instead of panicking).
    unsafe extern "C" {
        fn signal(sig: i32, handler: usize) -> usize;
    }
    unsafe {
        signal(13 /* SIGPIPE */, 0 /* SIG_DFL */);
    }
}

/// The stack of the main thread on Linux and macOS. Windows gives it 1 MiB, too little for the command
/// line's parser and commands.
const STACK: usize = 8 << 20;

fn main() {
    let main = std::thread::Builder::new().name("main".into()).stack_size(STACK).spawn(run).expect("starting a thread");
    if main.join().is_err() {
        std::process::exit(101); // it panicked, and said so
    }
}

fn run() {
    update::cleanup();
    let args = cli::Cli::parse();
    #[cfg(unix)]
    if !matches!(args.command, cli::Commands::Serve { .. }) {
        default_sigpipe();
    }
    let helping = matches!(args.command, cli::Commands::Join { .. });
    let _ = ctrlc::set_handler(move || {
        if engine::SHUTDOWN.swap(true, Ordering::SeqCst) {
            eprintln!("\nForced exit.");
            std::process::exit(130);
        }
        if helping {
            return eprintln!("\nNo longer helping; the server runs what was left.");
        }
        eprintln!("\nShutting down: stopping agents and requeueing their tasks (Ctrl+C again to force)...");
    });
    if let Err(e) = cli::main(args) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
