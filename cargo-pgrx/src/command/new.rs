//LICENSE Portions Copyright 2019-2021 ZomboDB, LLC.
//LICENSE
//LICENSE Portions Copyright 2021-2023 Technology Concepts & Design, Inc.
//LICENSE
//LICENSE Portions Copyright 2023-2023 PgCentral Foundation, Inc. <contact@pgcentral.org>
//LICENSE
//LICENSE All rights reserved.
//LICENSE
//LICENSE Use of this source code is governed by the MIT license that can be found in the LICENSE file.
use eyre::{WrapErr, eyre};
use std::io::Write;
use std::path::PathBuf;

use crate::CommandExecute;

/// Create a new extension crate
#[derive(clap::Args, Debug)]
#[clap(author)]
pub(crate) struct New {
    /// The name of the extension
    name: String,
    /// Create a background worker template
    #[clap(long, short)]
    bgworker: bool,
    /// Write into an existing directory, overwriting template files
    #[clap(long)]
    force: bool,
    #[clap(from_global, action = ArgAction::Count)]
    verbose: u8,
}

impl CommandExecute for New {
    #[tracing::instrument(level = "error", skip(self))]
    fn execute(self) -> eyre::Result<()> {
        validate_extension_name(&self.name)?;
        let path = PathBuf::from(&self.name);
        create_crate_template(path, &self.name, self.bgworker, self.force)
    }
}

fn validate_extension_name(extname: &str) -> eyre::Result<()> {
    for c in extname.chars() {
        if !c.is_alphanumeric() && c != '_' && !c.is_lowercase() {
            return Err(eyre!("Extension name must be in the set of [a-z0-9_]"));
        }
    }
    Ok(())
}

#[tracing::instrument(skip_all, fields(path, name))]
pub(crate) fn create_crate_template(
    path: PathBuf,
    name: &str,
    is_bgworker: bool,
    force: bool,
) -> eyre::Result<()> {
    if !force {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => {
                return Err(eyre!(
                    "destination `{}` already exists; pass `--force` to write the template there and overwrite existing template files",
                    path.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).wrap_err_with(|| {
                    format!("failed to inspect destination `{}`", path.display())
                });
            }
        }
    }

    create_directory_structure(path.clone())?;
    create_control_file(path.clone(), name)?;
    create_cargo_toml(path.clone(), name)?;
    create_dotcargo_config_toml(path.clone(), name)?;
    create_lib_rs(path.clone(), name, is_bgworker)?;
    create_git_ignore(path.clone(), name)?;
    create_setup_sql(path.clone(), name)?;
    create_setup_out(path.clone(), name)?;

    Ok(())
}

fn create_directory_structure(root: PathBuf) -> Result<(), std::io::Error> {
    std::fs::create_dir_all(root.join(".cargo"))?;
    std::fs::create_dir_all(root.join("src"))?;
    std::fs::create_dir_all(root.join("tests").join("pg_regress").join("expected"))?;
    std::fs::create_dir_all(root.join("tests").join("pg_regress").join("sql"))?;
    std::fs::create_dir_all(root.join("sql"))?;

    Ok(())
}

fn create_control_file(mut filename: PathBuf, name: &str) -> Result<(), std::io::Error> {
    filename.push(format!("{name}.control"));
    let mut file = std::fs::File::create(filename)?;

    file.write_all(format!(include_str!("../templates/control"), name = name).as_bytes())?;

    Ok(())
}

fn create_cargo_toml(mut filename: PathBuf, name: &str) -> Result<(), std::io::Error> {
    filename.push("Cargo.toml");
    let mut file = std::fs::File::create(filename)?;

    file.write_all(format!(include_str!("../templates/cargo_toml"), name = name).as_bytes())?;

    Ok(())
}

fn create_dotcargo_config_toml(mut filename: PathBuf, _name: &str) -> Result<(), std::io::Error> {
    filename.push(".cargo");
    filename.push("config.toml");
    let mut file = std::fs::File::create(filename)?;

    file.write_all(include_bytes!("../templates/cargo_config_toml"))?;

    Ok(())
}

fn create_lib_rs(
    mut filename: PathBuf,
    name: &str,
    is_bgworker: bool,
) -> Result<(), std::io::Error> {
    filename.push("src");
    filename.push("lib.rs");
    let mut file = std::fs::File::create(filename)?;

    if is_bgworker {
        file.write_all(
            format!(include_str!("../templates/bgworker_lib_rs"), name = name).as_bytes(),
        )?;
    } else {
        file.write_all(format!(include_str!("../templates/lib_rs"), name = name).as_bytes())?;
    }

    Ok(())
}

fn create_git_ignore(mut filename: PathBuf, _name: &str) -> Result<(), std::io::Error> {
    filename.push(".gitignore");
    let mut file = std::fs::File::create(filename)?;

    file.write_all(include_bytes!("../templates/gitignore"))?;

    Ok(())
}

fn create_setup_sql(mut filename: PathBuf, name: &str) -> Result<(), std::io::Error> {
    filename.push("tests");
    filename.push("pg_regress");
    filename.push("sql");
    filename.push("setup.sql");
    let mut file = std::fs::File::create(filename)?;
    file.write_all(format!(include_str!("../templates/setup_sql"), name = name).as_bytes())?;
    Ok(())
}

fn create_setup_out(mut filename: PathBuf, name: &str) -> Result<(), std::io::Error> {
    filename.push("tests");
    filename.push("pg_regress");
    filename.push("expected");
    filename.push("setup.out");
    let mut file = std::fs::File::create(filename)?;
    file.write_all(format!(include_str!("../templates/setup_out"), name = name).as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_template_in_new_directory() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("my_ext");

        create_crate_template(path.clone(), "my_ext", false, false).unwrap();

        assert!(path.join("Cargo.toml").is_file());
        assert!(path.join("src/lib.rs").is_file());
    }

    #[test]
    fn refuses_existing_destination_without_force_and_allows_force() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("my_ext");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("README.md"), "existing").unwrap();

        let error = create_crate_template(path.clone(), "my_ext", true, false).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("already exists"), "{message}");
        assert!(message.contains("--force"), "{message}");
        assert!(!path.join("src/lib.rs").exists());

        create_crate_template(path.clone(), "my_ext", true, true).unwrap();
        let lib_rs = path.join("src/lib.rs");
        assert!(lib_rs.is_file());
        assert_eq!(std::fs::read_to_string(path.join("README.md")).unwrap(), "existing");

        std::fs::write(&lib_rs, "// keep me").unwrap();
        create_crate_template(path.clone(), "my_ext", true, true).unwrap();
        assert_ne!(std::fs::read_to_string(&lib_rs).unwrap(), "// keep me");
    }
}
