//! CodingHub CLI binary entry point (`codinghub` multi-call binary).

use std::collections::HashMap;

fn main() {
    if let Err(err) = codinghub_rpc_types::runtime_dir::init_runtime_dir_env() { eprintln!("{err}"); std::process::exit(1); }
    let mut argv = std::env::args_os();
    let argv0 = argv.next().map(|a| a.to_string_lossy().into_owned()).unwrap_or_else(|| "codinghub".to_string());
    let args: Vec<String> = argv.map(|a| a.to_string_lossy().into_owned()).collect();
    let env: HashMap<String, String> = std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .collect();
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let code = codinghub_cli::run::run_guarded(&argv0, &args, &env, &cwd);
    std::process::exit(code);
}
