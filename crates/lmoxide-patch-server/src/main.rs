fn main() -> anyhow::Result<()> {
    let rt = tokio::runtime::Runtime::new()?;
    let result = rt.block_on(lmoxide_patch_server::run_cli());
    // Client files still being hashed (a blocking task) would otherwise hold the exit until
    // they're done: a stop during the first hashing hung until the process was killed.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}
