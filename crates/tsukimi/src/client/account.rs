use anyhow::{
    Context,
    Result,
    anyhow,
    ensure,
};
use serde::{
    Deserialize,
    Serialize,
};
use url::Url;

use crate::ui::provider::descriptor::VecSerialize;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServerType {
    #[default]
    Emby = 0,
    Jellyfin = 1,
}

impl ServerType {
    pub fn index(self) -> u32 {
        self as u32
    }

    pub fn from_index(index: u32) -> Self {
        match index {
            1 => Self::Jellyfin,
            _ => Self::Emby,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct Route {
    pub name: String,
    pub server: String,
    pub port: String,
    #[serde(default)]
    pub path: Option<String>,
}

impl Route {
    pub fn from_url(name: String, address: &str) -> Result<Self> {
        let url = Url::parse(address)?;
        let scheme = url.scheme();
        ensure!(matches!(scheme, "http" | "https"), "Invalid server address");
        let host = url.host_str().context("Invalid server address")?;
        let port = url.port_or_known_default().context("Invalid server port")?;
        let path = url.path().trim_matches('/');
        Ok(Self {
            name,
            server: format!("{scheme}://{host}"),
            port: port.to_string(),
            path: (!path.is_empty()).then(|| path.to_owned()),
        })
    }

    pub fn url(&self) -> Result<Url> {
        build_url(&self.server, &self.port, self.path.as_deref())
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct Account {
    pub servername: String,
    pub server: String,
    pub username: String,
    pub password: String,
    pub port: String,
    pub user_id: String,
    pub access_token: String,
    pub server_type: Option<ServerType>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub route_name: Option<String>,
    #[serde(default)]
    pub routes: Vec<Route>,
    #[serde(default)]
    pub active_route: Option<usize>,
}

impl Account {
    pub fn main_route_name(&self) -> &str {
        self.route_name.as_deref().unwrap_or(&self.servername)
    }

    pub fn main_url(&self) -> Result<Url> {
        build_url(&self.server, &self.port, self.path.as_deref())
    }

    pub fn url(&self) -> Result<Url> {
        self.active_route
            .and_then(|index| self.routes.get(index))
            .map_or_else(|| self.main_url(), Route::url)
    }

    /// Whether both accounts resolve to the same effective server endpoint.
    ///
    /// Access tokens are issued per server, so a stored token is only valid
    /// while the endpoint that issued it stays unchanged.
    pub fn same_endpoint(&self, other: &Self) -> bool {
        matches!(
            (self.url(), other.url()),
            (Ok(url), Ok(other_url)) if url == other_url
        )
    }
}

fn build_url(url_str: &str, port: &str, path: Option<&str>) -> Result<Url> {
    let mut url = Url::parse(url_str)?;
    let port = port.parse::<u16>().context("Invalid server port")?;
    url.set_port(Some(port))
        .map_err(|_| anyhow!("Failed to set port"))?;
    let prefix = path.unwrap_or_else(|| url.path()).trim().trim_matches('/');
    let path = if prefix.is_empty() {
        "/".to_owned()
    } else {
        format!("/{prefix}/")
    };
    url.set_path(&path);
    Ok(url)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type")]
pub struct Accounts {
    pub accounts: Vec<Account>,
}

impl VecSerialize<Account> for Vec<Account> {
    fn to_string(&self) -> String {
        serde_json::to_string(&self).expect("Failed to serialize Vec<Descriptor>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(server: &str, port: &str, path: Option<&str>) -> Account {
        Account {
            servername: "server".to_owned(),
            server: server.to_owned(),
            port: port.to_owned(),
            path: path.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn same_endpoint_ignores_unrelated_fields() {
        let old = account("https://example.com", "443", None);
        let mut new = account("https://example.com", "443", None);
        new.servername = "renamed".to_owned();
        new.username = "another-user".to_owned();

        assert!(new.same_endpoint(&old));
    }

    #[test]
    fn same_endpoint_detects_main_endpoint_changes() {
        let old = account("https://old.example.com", "443", None);

        assert!(!account("https://new.example.com", "443", None).same_endpoint(&old));
        assert!(!account("https://old.example.com", "8443", None).same_endpoint(&old));
        assert!(!account("https://old.example.com", "443", Some("jellyfin")).same_endpoint(&old));
        assert!(!account("http://old.example.com", "80", None).same_endpoint(&old));
    }

    #[test]
    fn same_endpoint_detects_active_route_changes() {
        let mut old = account("https://example.com", "443", None);
        old.routes = vec![
            Route {
                name: "wan".to_owned(),
                server: "https://wan.example.com".to_owned(),
                port: "443".to_owned(),
                path: None,
            },
            Route {
                name: "lan".to_owned(),
                server: "https://lan.example.com".to_owned(),
                port: "443".to_owned(),
                path: None,
            },
        ];
        old.active_route = Some(0);

        let mut renamed_route = old.clone();
        renamed_route.routes[0].name = "renamed".to_owned();
        assert!(renamed_route.same_endpoint(&old));

        let mut changed_address = old.clone();
        changed_address.routes[0].server = "https://new.example.com".to_owned();
        assert!(!changed_address.same_endpoint(&old));

        let mut changed_route = old.clone();
        changed_route.active_route = Some(1);
        assert!(!changed_route.same_endpoint(&old));
    }
}
