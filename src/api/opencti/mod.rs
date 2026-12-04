use crate::api::{ApiWorkload, ComposerApi, WorkloadStatus, HttpClientConfig, build_http_client};
use crate::config::settings::Daemon;
use async_trait::async_trait;
use cynic::Operation;
use cynic::http::CynicReqwestError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::time::Duration;
use aws_lc_rs::rsa::PrivateDecryptingKey;

pub mod connector;
pub mod manager;
pub mod error_handler;

const BEARER: &str = "Bearer";
const AUTHORIZATION_HEADER: &str = "Authorization";

#[cynic::schema("opencti")]
pub mod opencti {}

pub struct ApiOpenCTI {
    api_uri: String,
    http_client: reqwest::Client,
    bearer: String,
    daemon: Daemon,
    logs_schedule: u64,
    private_key: PrivateDecryptingKey,
}

impl ApiOpenCTI {
    pub fn new() -> Self {
        let settings = crate::settings();
        let bearer = format!("{} {}", BEARER, settings.opencti.token);
        let api_uri = format!("{}/graphql", &settings.opencti.url);
        let daemon = settings.opencti.daemon.clone();
        let logs_schedule = settings.opencti.logs_schedule;
        // Use the singleton private key
        let private_key = crate::private_key().clone();

        let http_client = build_http_client(&HttpClientConfig {
            request_timeout: settings.opencti.request_timeout,
            connect_timeout: settings.opencti.connect_timeout,
            unsecured_certificate: settings.opencti.unsecured_certificate,
            with_proxy: settings.opencti.with_proxy,
            http_proxy: settings.opencti.http_proxy.clone(),
            https_proxy: settings.opencti.https_proxy.clone(),
            no_proxy: settings.opencti.no_proxy.clone(),
            platform_name: "opencti".into(),
        })
        .unwrap_or_else(|e| panic!("Failed to build HTTP client for platform 'opencti': {}", e));

        Self {
            api_uri,
            http_client,
            bearer,
            daemon,
            logs_schedule,
            private_key
        }
    }

    pub async fn query_fetch<R, V>(
        &self,
        query: Operation<R, V>,
    ) -> Result<cynic::GraphQlResponse<R>, CynicReqwestError>
    where
        V: Serialize,
        R: DeserializeOwned + 'static,
    {
        use cynic::http::ReqwestExt;
        self.http_client
            .post(self.api_uri.clone())
            .header(AUTHORIZATION_HEADER, self.bearer.clone().as_str())
            .run_graphql(query)
            .await
    }
}

#[async_trait]
impl ComposerApi for ApiOpenCTI {
    fn daemon(&self) -> &Daemon {
        &self.daemon
    }

    fn platform(&self) -> &'static str {
        "opencti"
    }

    fn post_logs_schedule(&self) -> Duration {
        Duration::from_secs(self.logs_schedule)
    }

    async fn version(&self) -> Option<String> {
        manager::get_version::version(self).await
    }

    async fn ping_alive(&self) -> Option<String> {
        manager::post_ping::ping(self).await
    }

    async fn register(&self) {
        manager::post_register::register(self).await
    }

    async fn workloads(&self) -> Option<Vec<ApiWorkload>> {
        connector::get_listing::list(self).await
    }

    async fn patch_status(&self, id: String, status: WorkloadStatus) -> Option<ApiWorkload> {
        connector::post_status::status(id, status, self).await
    }

    async fn patch_logs(&self, id: String, logs: Vec<String>) -> Option<String> {
        connector::post_logs::logs(id, logs, self).await
    }

    // OpenCTI's health input has no image digest nor termination field yet: they are
    // not sent (the termination still reaches the platform as a log line).
    async fn patch_health(&self, id: String, restart_count: u32, started_at: String, is_in_reboot_loop: bool, _image_digest: Option<String>, _last_termination: Option<crate::orchestrator::ContainerTermination>) -> Option<String> {
        connector::post_health::health(id, restart_count, started_at, is_in_reboot_loop, self).await
    }
}

#[cfg(test)]
mod tests {
    const OPENCTI_SCHEMA: &str = include_str!("../../../api/opencti/opencti.graphql");

    fn enum_values(schema: &str, enum_name: &str) -> Vec<String> {
        let header = format!("enum {} {{", enum_name);
        let body = schema
            .split_once(&header)
            .unwrap_or_else(|| panic!("enum {} should be declared in the schema copy", enum_name))
            .1;
        let body = body.split_once('}').expect("enum body should be closed").0;
        body.lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(String::from)
            .collect()
    }

    #[test]
    fn schema_copy_declares_every_opencti_connector_type() {
        assert_eq!(
            enum_values(OPENCTI_SCHEMA, "ConnectorType"),
            vec![
                "EXTERNAL_IMPORT",
                "INTERNAL_IMPORT_FILE",
                "INTERNAL_ENRICHMENT",
                "INTERNAL_ANALYSIS",
                "INTERNAL_EXPORT_FILE",
                "INTERNAL_HUNT",
                "STREAM",
            ]
        );
    }
}
