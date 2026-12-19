//! Makes a password-protected zip for trying the extraction prompt: `locked_zip <out.zip> <password> <file or folder>...`.
fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let out = std::path::PathBuf::from(args.next().expect("out.zip"));
    let password = args.next().expect("password");
    let sources: Vec<std::path::PathBuf> = args.map(std::path::PathBuf::from).collect();
    let opts = rf_archive::CompressOptions {
        password: Some(password),
        ..Default::default()
    };
    rf_archive::compress_with(
        &sources,
        &out,
        rf_archive::Format::Zip,
        5,
        &opts,
        &mut |_| {},
        &|| false,
    )?;
    println!("made {}", out.display());
    Ok(())
}
