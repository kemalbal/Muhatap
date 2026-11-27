//! Console companion of `muhatap.exe`: the same command line, built as a console program so PowerShell and cmd wait
//! for it and report real exit codes. Runs the CLI in-process; `call` and `status` still use the control socket.

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        args.push("help".to_string());
    }
    std::process::exit(muhatap::cli::main_with(&args));
}
