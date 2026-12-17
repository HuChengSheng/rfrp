#[cfg(target_os = "linux")]
mod archive;

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("rfrp-backup requires Linux");
    std::process::exit(1);
}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    use clap::{Arg, Command, value_parser};
    use std::path::PathBuf;
    let file = |name: &'static str| Arg::new(name).long(name).required(true).value_parser(value_parser!(PathBuf));
    let role = || Arg::new("kind").long("kind").required(true)
        .value_parser(["native-gateway", "native-agent", "frp-store"]);
    let cmd = Command::new("rfrp-backup")
        .about("Offline encrypted backups of rfrp runtime identities and frp Store files")
        .subcommand_required(true)
        .subcommand(Command::new("keygen").about("Create a new private 32-byte key file").arg(file("out")))
        .subcommand(Command::new("create").about("Snapshot stopped services into a new encrypted file")
            .arg(role()).arg(file("key")).arg(file("root"))
            .arg(file("config").help("Relative path under root to native TOML or Store JSON"))
            .arg(file("out")))
        .subcommand(Command::new("verify").about("Authenticate and check an archive without writing files")
            .arg(role()).arg(file("key")).arg(file("input")))
        .subcommand(Command::new("restore").about("Restore into a new directory without replacing existing files")
            .arg(role()).arg(file("key")).arg(file("input")).arg(file("out")))
        .get_matches();
    let (op, args) = cmd.subcommand().unwrap();
    let path = |name: &str| args.get_one::<PathBuf>(name).unwrap().as_path();
    if op == "keygen" {
        archive::keygen(path("out"))?;
        println!("Created private backup key");
        return Ok(());
    }
    let kind = args.get_one::<String>("kind").unwrap();
    let cipher = archive::cipher(path("key"))?;
    let count = if op == "create" {
        archive::create(&cipher, kind, path("root"), path("config"), path("out"))?
    } else {
        archive::read(&cipher, kind, path("input"), (op == "restore").then(|| path("out")))?
    };
    println!("{op} succeeded (format 1, {kind}, {count} files)");
    Ok(())
}
