//! Unsupported loopback development access, never linked into the default release.

use crate::hosted::error::CliResult;
use crate::web::WebAccess;

pub(crate) fn access(address: &std::net::SocketAddr, login: String) -> CliResult<WebAccess> {
    Ok(WebAccess::Dev {
        login,
        origin: crate::web::WebOrigin::parse(&format!("http://{address}"))?,
    })
}
