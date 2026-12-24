//! Where gcloud keeps its files: the active configuration and the Application Default Credentials.

use crate::auth::types::AuthContext;
use crate::types::ProviderEnv;
use std::path::PathBuf;

const CONFIG_DIR: &str = "CLOUDSDK_CONFIG";
const APPDATA: &str = "APPDATA";
/// Every variable [`config_dir`] looks up.
const VARIABLES: [&str; 4] = [CONFIG_DIR, APPDATA, "HOME", "USERPROFILE"];

/// gcloud's configuration folder: `CLOUDSDK_CONFIG`, else `%APPDATA%\gcloud` on Windows, else
/// `~/.config/gcloud`.
///
/// DIVERGENCE(P-VERTEX-WIN): upstream looks for the credentials in `~/.config/gcloud` on every
/// system, where gcloud on Windows never writes them.
pub fn config_dir(windows: bool, lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let set = |name: &str| lookup(name).filter(|value| !value.is_empty());
    if let Some(dir) = set(CONFIG_DIR) {
        return Some(PathBuf::from(dir));
    }
    if windows && let Some(appdata) = set(APPDATA) {
        return Some(PathBuf::from(appdata).join("gcloud"));
    }
    home(set).map(|home| home.join(".config").join("gcloud"))
}

#[cfg(not(target_arch = "wasm32"))]
fn home(lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    maho_support::home_dir_from(
        |name| lookup(name).map(Into::into),
        maho_support::account_home,
    )
}

/// A browser has no home folder.
#[cfg(target_arch = "wasm32")]
fn home(_lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    None
}

/// The file `gcloud auth application-default login` writes.
pub fn adc_path(windows: bool, lookup: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    config_dir(windows, lookup).map(|dir| dir.join("application_default_credentials.json"))
}

/// [`adc_path`] on this system for an auth provider: a value of the `stored` credential wins over
/// `ctx`, as it does for the request.
pub async fn adc_path_in(ctx: &dyn AuthContext, stored: Option<&ProviderEnv>) -> Option<PathBuf> {
    let mut env = ProviderEnv::new();
    for name in VARIABLES {
        let value = match stored
            .and_then(|stored| stored.get(name))
            .filter(|value| !value.is_empty())
        {
            Some(value) => Some(value.clone()),
            None => ctx.env(name).await,
        };
        if let Some(value) = value {
            env.insert(name.to_owned(), value);
        }
    }
    adc_path(cfg!(windows), |name| env.get(name).cloned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_follows_the_variables_and_the_system() {
        let home = PathBuf::from("/home/u").join(".config").join("gcloud");
        let appdata = PathBuf::from(r"C:\Users\u\AppData\Roaming").join("gcloud");
        let config = PathBuf::from("/cfg");
        let home_var = ("HOME", "/home/u");
        let appdata_var = ("APPDATA", r"C:\Users\u\AppData\Roaming");
        type Vars<'a> = &'a [(&'a str, &'a str)];
        let cases: [(bool, Vars<'_>, &PathBuf); 9] = [
            (false, &[home_var], &home),
            (false, &[home_var, appdata_var], &home),
            (false, &[("USERPROFILE", "/home/u")], &home),
            (true, &[home_var, appdata_var], &appdata),
            (true, &[home_var], &home),
            (true, &[home_var, ("APPDATA", "")], &home),
            (
                true,
                &[home_var, appdata_var, ("CLOUDSDK_CONFIG", "/cfg")],
                &config,
            ),
            (false, &[home_var, ("CLOUDSDK_CONFIG", "/cfg")], &config),
            (false, &[home_var, ("CLOUDSDK_CONFIG", "")], &home),
        ];
        for (windows, vars, expected) in cases {
            let lookup = |name: &str| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            };
            assert_eq!(
                config_dir(windows, lookup).as_ref(),
                Some(expected),
                "windows={windows} {vars:?}"
            );
            assert_eq!(
                adc_path(windows, lookup),
                Some(expected.join("application_default_credentials.json")),
                "windows={windows} {vars:?}"
            );
        }
    }
}
