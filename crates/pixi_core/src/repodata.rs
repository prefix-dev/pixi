use pixi_utils::reqwest::ReqwestClientError;
use rattler_repodata_gateway::Gateway;

#[derive(Debug, thiserror::Error, miette::Diagnostic)]
pub enum GatewayInitError {
    #[error(transparent)]
    #[diagnostic(transparent)]
    Client(#[from] ReqwestClientError),
    #[error(transparent)]
    #[diagnostic(transparent)]
    CacheDir(#[from] pixi_config::CacheDirError),
}

pub trait Repodata {
    /// Returns the [`Gateway`] used by this project.
    fn repodata_gateway(&self) -> Result<&Gateway, GatewayInitError>;
}
