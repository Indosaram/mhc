//! `pi-ai` binary (senpi packages/ai package.json `bin`): runs `maho_ai::cli::main`.

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    let args = match maho_support::utf8_args() {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let result = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|runtime| runtime.block_on(maho_ai::cli::main(&args)));
    if let Err(error) = result {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
}

#[cfg(target_arch = "wasm32")]
fn main() {}
