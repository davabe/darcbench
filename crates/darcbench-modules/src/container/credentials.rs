//! Short-lived fixture credentials. Keep these out of public launch options,
//! argument vectors, diagnostic excerpts and the session identifier.

use super::{ContainerError, Image};

pub(super) struct Credentials {
    application: String,
    root: String,
}

impl Credentials {
    pub(super) fn new(application: &[u8; 16], root: &[u8; 16]) -> Self {
        Self {
            application: hex::encode(application),
            root: hex::encode(root),
        }
    }

    /// The closed set of environment variables forwarded from a fresh
    /// client environment. The two WordPress clients use the same database.
    fn names(image: &Image) -> &'static [&'static str] {
        match image.key {
            "postgres" => &["POSTGRES_PASSWORD", "PGPASSWORD"],
            "mariadb" => &["MARIADB_PASSWORD", "MARIADB_ROOT_PASSWORD"],
            "wordpress" | "wordpress-cli" => &["WORDPRESS_DB_PASSWORD"],
            _ => &[],
        }
    }

    pub(super) fn environment(&self, image: &Image) -> Vec<(&'static str, &str)> {
        Self::names(image)
            .iter()
            .map(|&name| {
                let value = if name == "MARIADB_ROOT_PASSWORD" {
                    &self.root
                } else {
                    &self.application
                };
                (name, value.as_str())
            })
            .collect()
    }

    pub(super) fn append_names(args: &mut Vec<String>, image: &Image) {
        for &name in Self::names(image) {
            args.push("--env".into());
            args.push(name.into());
        }
    }

    /// The caller supplies only non-sensitive settings. Reject overrides
    /// before reaching a launch or a cleanup command.
    pub(super) fn check_public(env: &[String]) -> Result<(), ContainerError> {
        if env.iter().any(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            key.ends_with("PASSWORD") || key.ends_with("PASSWORD_FILE")
        }) {
            return Err(ContainerError::PrivateEnvironment);
        }
        Ok(())
    }

    pub(super) fn redact(&self, text: &mut String) {
        for value in [&self.application, &self.root] {
            if text.contains(value) {
                *text = text.replace(value, "[redacted]");
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::container::Session;

    #[test]
    fn the_stack_shares_one_application_secret_and_no_root_password() {
        let first = Session::create().unwrap();
        let next = Session::create().unwrap();
        let credentials = &first.credentials;
        assert!(credentials.root != credentials.application);
        assert!(credentials.root != first.id && credentials.application != first.id);
        assert!(credentials.root != next.credentials.root);
        assert!(credentials.application != next.credentials.application);
        for key in ["wordpress", "wordpress-cli"] {
            let image = Image::from_allow_list(key).unwrap();
            let values = credentials.environment(image);
            assert!(values == [("WORDPRESS_DB_PASSWORD", credentials.application.as_str())]);
        }
        let maria = Image::from_allow_list("mariadb").unwrap();
        let values = credentials.environment(maria);
        assert!(values.contains(&("MARIADB_PASSWORD", &credentials.application)));
        assert!(values.contains(&("MARIADB_ROOT_PASSWORD", &credentials.root)));
    }
}
