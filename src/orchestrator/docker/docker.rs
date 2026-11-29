use crate::api::{ApiWorkload, WorkloadStatus};
use crate::config::settings::{Daemon, Docker as DockerOptions, Registry};
use crate::orchestrator::docker::compat::{self, CompatApi};
use crate::orchestrator::docker::{ContainerEngine, DockerOrchestrator};
use crate::orchestrator::image::Image;
use crate::api::PROXY_CA_CERT_MOUNT_PATH;
use crate::orchestrator::ensure_proxy_ca_file;
use crate::orchestrator::{
    dedup_containers, docker_termination, manager_label_filters, running_image_digest,
    with_previous_logs, ImagePullError, LogHistory, Orchestrator, OrchestratorContainer,
};
use async_trait::async_trait;
use bollard::auth::DockerCredentials;
use bollard::errors::Error as BollardError;
use bollard::{API_DEFAULT_VERSION, Docker};

use bollard::models::{ContainerCreateBody, HostConfig};
use bollard::query_parameters::{
    CreateContainerOptions, CreateImageOptions, InspectContainerOptions, ListContainersOptions,
    LogsOptions, RemoveContainerOptions, StartContainerOptions, StopContainerOptions,
};
use futures::future;
use futures::{StreamExt, TryStreamExt};
use std::collections::HashMap;
use std::time::Duration;
use tracing::{debug, error, info};

/// Request timeout of the bollard client, in seconds.
pub(crate) const CLIENT_TIMEOUT: u64 = 120;
#[cfg(unix)]
const DEFAULT_DOCKER_SOCKET: &str = "/var/run/docker.sock";

fn default_docker_socket() -> &'static str {
    #[cfg(unix)]
    {
        DEFAULT_DOCKER_SOCKET
    }
    #[cfg(not(unix))]
    {
        "npipe:////./pipe/docker_engine"
    }
}

/// Docker API endpoint: a filesystem socket, or a tcp/http/ssh URL.
/// A configured `socket_path` wins. Otherwise `DOCKER_HOST` is used: `unix://PATH`
/// becomes that path (an empty path falls back to the default socket) and any other
/// scheme is kept as a URL. An unset host uses the default socket.
pub(crate) fn resolve_docker_endpoint(socket_path: Option<&str>, docker_host: Option<&str>) -> String {
    if let Some(path) = socket_path.map(str::trim).filter(|path| !path.is_empty()) {
        return path.strip_prefix("unix://").filter(|path| !path.is_empty()).unwrap_or(path).to_string();
    }
    match docker_host.map(str::trim).filter(|host| !host.is_empty()) {
        Some(host) => match host.strip_prefix("unix://") {
            Some("") => default_docker_socket().to_string(),
            Some(path) => path.to_string(),
            None => host.to_string(),
        },
        None => default_docker_socket().to_string(),
    }
}

pub(crate) fn connect_docker_client(endpoint: &str) -> Result<Docker, BollardError> {
    if endpoint.contains("://") {
        Docker::connect_with_host(endpoint)
    } else {
        Docker::connect_with_socket(endpoint, CLIENT_TIMEOUT, API_DEFAULT_VERSION)
    }
}

/// Wait for the engine to answer and select a Docker API version it supports.
pub(crate) async fn wait_for_docker(endpoint: &str, retry_interval: Duration) -> Docker {
    loop {
        let negotiated = match connect_docker_client(endpoint) {
            Ok(docker) => docker.negotiate_version().await,
            Err(err) => Err(err),
        };
        match negotiated {
            Ok(docker) => return docker,
            Err(err) => {
                error!(
                    error = err.to_string(),
                    retry_in_seconds = retry_interval.as_secs(),
                    "Cannot query the Docker API: check that the daemon is running and that the configured endpoint is accessible"
                );
                tokio::time::sleep(retry_interval).await;
            }
        }
    }
}

impl DockerOrchestrator {
    /// Connect to the Docker API socket, waiting for the API to answer.
    pub async fn new(daemon: &Daemon, retry_interval: Duration) -> Self {
        let options = daemon.docker.clone();
        let socket_path = options.as_ref().and_then(|options| options.socket_path.clone());
        let docker_host = std::env::var("DOCKER_HOST").ok();
        let endpoint = resolve_docker_endpoint(socket_path.as_deref(), docker_host.as_deref());
        let docker = wait_for_docker(&endpoint, retry_interval).await;
        info!(
            socket = endpoint.as_str(),
            api_version = docker.client_version().to_string(),
            "Connected to Docker"
        );
        #[cfg(unix)]
        let compat = if endpoint.contains("://") {
            None
        } else {
            CompatApi::new(&endpoint, Some(docker.client_version().to_string())).ok()
        };
        #[cfg(not(unix))]
        let compat = None;
        Self::with_engine(docker, ContainerEngine::Docker, compat, options, daemon.registry.clone())
    }

    pub(crate) fn with_engine(
        docker: Docker,
        engine: ContainerEngine,
        compat: Option<CompatApi>,
        options: Option<DockerOptions>,
        registry: Option<Registry>,
    ) -> Self {
        Self {
            docker,
            engine,
            compat,
            options,
            registry,
            log_history: LogHistory::default(),
        }
    }

    pub fn convert_labels(labels: Vec<String>) -> HashMap<String, String> {
        labels
            .iter()
            .filter_map(|label| label.split_once('='))
            .map(|(key, value)| (key.into(), value.into()))
            .collect()
    }

    pub fn normalize_name(name: Option<String>) -> String {
        name.unwrap_or_default().trim_start_matches('/').into()
    }

    /// Podman goes through the compatible API client: bollard rejects some of its states.
    fn podman_api(&self) -> Option<&CompatApi> {
        match self.engine {
            ContainerEngine::Podman => self.compat.as_ref(),
            ContainerEngine::Docker => None,
        }
    }

    /// List the containers carrying the given `key=value` label.
    async fn list_by_label(&self, label: String) -> Vec<OrchestratorContainer> {
        if let Some(compat) = self.podman_api() {
            return match compat.list_containers(&label).await {
                Ok(containers) => containers.into_iter().map(container_from_summary).collect(),
                Err(err) => {
                    error!(error = err, "Error fetching containers");
                    Vec::new()
                }
            };
        }
        let list_container_filters: HashMap<String, Vec<String>> =
            HashMap::from([("label".to_string(), Vec::from([label]))]);

        let container_result = self
            .docker
            .list_containers(Some(ListContainersOptions {
                all: true,
                filters: Some(list_container_filters),
                ..Default::default()
            }))
            .await;
        match container_result {
            Ok(containers) => containers
                .into_iter()
                .map(|docker_container| {
                    let container_name: Option<String> = docker_container
                        .names
                        .and_then(|names| names.into_iter().next());
                    OrchestratorContainer {
                        id: docker_container.id.unwrap_or_default(),
                        name: DockerOrchestrator::normalize_name(container_name),
                        state: docker_container
                            .state
                            .map(|state| state.to_string())
                            .unwrap_or_default(),
                        envs: HashMap::new(),
                        labels: docker_container.labels.unwrap_or_default(),
                        restart_count: 0, // Not available in list, will be updated by get()
                        started_at: None, // Not available in list, will be updated by get()
                        image_pull_error: None,
                        image_digest: None,
                        last_termination: None,
                    }
                })
                .collect(),
            Err(err) => {
                error!(error = err.to_string(), "Error fetching containers");
                Vec::new()
            }
        }
    }

    pub(crate) async fn pull_image(
        &self,
        image: &str,
        credentials: Option<DockerCredentials>,
    ) -> Result<(), String> {
        if credentials.is_some()
            && let Some(compat) = &self.compat
        {
            info!(image = image, "Pulling image");
            return compat.pull_image(image, credentials.as_ref()).await;
        }
        let mut docker = self.docker.clone();
        if let Some(credentials) = credentials {
            // Bollard uses standard Base64. Keep its transport and stream handling,
            // but send the same base64url registry auth as the Unix compatibility client.
            let auth = compat::encode_registry_auth(&credentials);
            docker = docker.with_request_modifier(move |mut request| {
                let header = request
                    .headers_mut()
                    .entry("x-registry-auth")
                    .or_insert_with(|| {
                        auth.parse()
                            .expect("base64url is a valid HTTP header value")
                    });
                header.set_sensitive(true);
                request
            });
        }
        let mut pull = docker.create_image(
            Some(CreateImageOptions {
                from_image: Some(image.to_string()),
                ..Default::default()
            }),
            None,
            None,
        );
        loop {
            match tokio::time::timeout(compat::PULL_IDLE_TIMEOUT, pull.next()).await {
                Ok(Some(Ok(info))) => info!(
                    "{} {:?} {:?} pulling...",
                    image,
                    info.status.as_deref(),
                    info.progress_detail.as_ref()
                ),
                Ok(Some(Err(err))) => return Err(err.to_string()),
                Ok(None) => return Ok(()),
                Err(_) => return Err(compat::pull_stalled_error(compat::PULL_IDLE_TIMEOUT)),
            }
        }
    }
}

fn container_from_inspect(inspect: compat::ContainerInspect) -> OrchestratorContainer {
    let state = inspect.state.unwrap_or_default();
    let config = inspect.config.unwrap_or_default();
    OrchestratorContainer {
        id: inspect.id,
        name: DockerOrchestrator::normalize_name(inspect.name),
        state: compat::normalize_state(state.status.as_deref().unwrap_or_default()),
        envs: DockerOrchestrator::convert_labels(config.env.unwrap_or_default()),
        labels: config.labels.unwrap_or_default(),
        restart_count: inspect.restart_count.unwrap_or(0).max(0) as u32,
        started_at: state.started_at,
        image_pull_error: None,
        image_digest: running_image_digest(&[], inspect.image.as_deref()),
        last_termination: docker_termination(
            state.running.unwrap_or(false),
            state.exit_code,
            state.oom_killed,
            state.error.as_deref(),
            state.finished_at.as_deref(),
        ),
    }
}

fn container_from_summary(summary: compat::ContainerSummary) -> OrchestratorContainer {
    OrchestratorContainer {
        id: summary.id,
        name: DockerOrchestrator::normalize_name(
            summary.names.and_then(|names| names.into_iter().next()),
        ),
        state: compat::normalize_state(summary.state.as_deref().unwrap_or_default()),
        envs: HashMap::new(),
        labels: summary.labels.unwrap_or_default(),
        restart_count: 0, // Not available in list, will be updated by get()
        started_at: None, // Not available in list, will be updated by get()
        image_pull_error: None,
        image_digest: None,
        last_termination: None,
    }
}

/// Build the host configuration of a workload container from the daemon options.
pub(crate) fn build_host_config(
    options: Option<&DockerOptions>,
    engine: ContainerEngine,
    proxy_ca_host_path: Option<String>,
) -> HostConfig {
    let mut host_config = HostConfig::default();

    if let Some(docker_opts) = options {
        if let Some(network_mode) = &docker_opts.network_mode {
            host_config.network_mode = Some(network_mode.clone());
        }
        if let Some(extra_hosts) = &docker_opts.extra_hosts {
            host_config.extra_hosts = Some(extra_hosts.clone());
        }
        if let Some(dns) = &docker_opts.dns {
            host_config.dns = Some(dns.clone());
        }
        if let Some(dns_search) = &docker_opts.dns_search {
            host_config.dns_search = Some(dns_search.clone());
        }
        if let Some(privileged) = docker_opts.privileged {
            host_config.privileged = Some(privileged);
        }
        if let Some(cap_add) = &docker_opts.cap_add {
            host_config.cap_add = Some(cap_add.clone());
        }
        if let Some(cap_drop) = &docker_opts.cap_drop {
            host_config.cap_drop = Some(cap_drop.clone());
        }
        if let Some(security_opt) = &docker_opts.security_opt {
            host_config.security_opt = Some(security_opt.clone());
        }
        if let Some(userns_mode) = &docker_opts.userns_mode {
            host_config.userns_mode = Some(userns_mode.clone());
        }
        if let Some(pid_mode) = &docker_opts.pid_mode {
            host_config.pid_mode = Some(pid_mode.clone());
        }
        if let Some(ipc_mode) = &docker_opts.ipc_mode {
            host_config.ipc_mode = Some(ipc_mode.clone());
        }
        if let Some(uts_mode) = &docker_opts.uts_mode {
            host_config.uts_mode = Some(uts_mode.clone());
        }
        if let Some(runtime) = &docker_opts.runtime {
            host_config.runtime = Some(runtime.clone());
        }
        if let Some(shm_size) = docker_opts.shm_size {
            host_config.shm_size = Some(shm_size);
        }
        if let Some(sysctls) = &docker_opts.sysctls {
            host_config.sysctls = Some(sysctls.clone());
        }
        if let Some(ulimits) = &docker_opts.ulimits {
            // Convert ulimits from HashMap to bollard's expected format
            let ulimits_vec: Vec<bollard::models::ResourcesUlimits> = ulimits
                .iter()
                .filter_map(|ulimit_map| {
                    if let (Some(name), Some(soft), Some(hard)) = (
                        ulimit_map.get("name").and_then(|v| v.as_str()),
                        ulimit_map.get("soft").and_then(|v| v.as_i64()),
                        ulimit_map.get("hard").and_then(|v| v.as_i64()),
                    ) {
                        Some(bollard::models::ResourcesUlimits {
                            name: Some(name.to_string()),
                            soft: Some(soft),
                            hard: Some(hard),
                        })
                    } else {
                        None
                    }
                })
                .collect();
            if !ulimits_vec.is_empty() {
                host_config.ulimits = Some(ulimits_vec);
            }
        }
    }

    if let Some(proxy_ca_host_path) = proxy_ca_host_path {
        // On SELinux hosts (RHEL, SUSE), Podman must relabel the file for the container to read it.
        let mount_options = match engine {
            ContainerEngine::Podman => "ro,z",
            ContainerEngine::Docker => "ro",
        };
        let mut binds = host_config.binds.unwrap_or_default();
        binds.push(format!(
            "{}:{}:{}",
            proxy_ca_host_path, PROXY_CA_CERT_MOUNT_PATH, mount_options
        ));
        host_config.binds = Some(binds);
    }

    host_config
}

#[async_trait]
impl Orchestrator for DockerOrchestrator {
    async fn get(&self, workload: &ApiWorkload) -> Option<OrchestratorContainer> {
        let container_name = workload.container_name();
        if let Some(compat) = self.podman_api() {
            return match compat.inspect_container(&container_name).await {
                Ok(Some(inspect)) => {
                    let image_id = inspect.image.clone();
                    let mut container = container_from_inspect(inspect);
                    if let Some(image_id) = image_id {
                        let repo_digests = match compat.inspect_image(&image_id).await {
                            Ok(Some(image)) => image.repo_digests.unwrap_or_default(),
                            _ => Vec::new(),
                        };
                        container.image_digest =
                            running_image_digest(&repo_digests, Some(&image_id));
                    }
                    Some(container)
                }
                Ok(None) => {
                    debug!(name = container_name, "Could not find container");
                    None
                }
                Err(err) => {
                    error!(name = container_name, error = err, "Could not inspect container");
                    None
                }
            };
        }
        let opts = Some(InspectContainerOptions::default());
        let container = self
            .docker
            .inspect_container(container_name.as_str(), opts)
            .await;
        match container {
            Ok(docker_container) => {
                let image_id = docker_container.image.clone();
                let repo_digests = match &image_id {
                    Some(image_id) => self
                        .docker
                        .inspect_image(image_id)
                        .await
                        .ok()
                        .and_then(|image| image.repo_digests)
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                let state = docker_container.state.unwrap_or_default();
                let config = docker_container.config.unwrap_or_default();
                Some(OrchestratorContainer {
                    id: docker_container.id.unwrap_or_default(),
                    name: DockerOrchestrator::normalize_name(docker_container.name),
                    state: state.status.map(|status| status.to_string()).unwrap_or_default(),
                    envs: DockerOrchestrator::convert_labels(config.env.unwrap_or_default()),
                    labels: config.labels.unwrap_or_default(),
                    restart_count: docker_container.restart_count.unwrap_or(0) as u32,
                    started_at: state.started_at,
                    image_pull_error: None,
                    image_digest: running_image_digest(&repo_digests, image_id.as_deref()),
                    last_termination: docker_termination(
                        state.running.unwrap_or(false),
                        state.exit_code,
                        state.oom_killed,
                        state.error.as_deref(),
                        state.finished_at.as_deref(),
                    ),
                })
            }
            Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            }) => {
                debug!(name = container_name, "Could not find docker container");
                None
            }
            Err(err) => {
                error!(
                    name = container_name,
                    error = err.to_string(),
                    "Could not inspect docker container"
                );
                None
            }
        }
    }

    async fn list(&self) -> Vec<OrchestratorContainer> {
        let settings = crate::settings();
        let mut containers = Vec::new();
        for manager_label in manager_label_filters(&settings.manager.id) {
            containers.extend(self.list_by_label(manager_label).await);
        }
        dedup_containers(containers)
    }

    async fn start(&self, _container: &OrchestratorContainer, workload: &ApiWorkload) -> () {
        workload.display_env_variables();
        let container_name = workload.container_name();
        let _ = self
            .docker
            .start_container(container_name.as_str(), None::<StartContainerOptions>)
            .await;
    }

    async fn stop(&self, _container: &OrchestratorContainer, workload: &ApiWorkload) -> () {
        let container_name = workload.container_name();
        let _ = self
            .docker
            .stop_container(container_name.as_str(), None::<StopContainerOptions>)
            .await;
    }

    async fn remove(&self, container: &OrchestratorContainer) -> () {
        if let Some(workload_id) = container.workload_id() {
            self.log_history.forget(workload_id);
        }
        let container_name = container.name.as_str();
        let remove_response = self
            .docker
            .remove_container(
                container_name,
                Some(RemoveContainerOptions {
                    v: true,
                    force: true,
                    link: false,
                }),
            )
            .await;
        match remove_response {
            Ok(_) => {
                info!(name = container_name, "Removed container");
            }
            Err(err) => {
                error!(
                    name = container_name,
                    error = err.to_string(),
                    "Could not remove container"
                );
            }
        }
    }

    async fn pull(&self, workload: &ApiWorkload) -> Result<(), ImagePullError> {
        let resolver = Image::new(
            self.registry.clone(),
            crate::settings().manager.image_tag_suffix.clone(),
        );
        let image = resolver.build_name(workload.image.clone());
        self.pull_image(&image, resolver.get_credentials())
            .await
            .map_err(|error| ImagePullError { image, error })
    }

    async fn resolve_image_digest(&self, workload: &ApiWorkload) -> Result<Option<String>, String> {
        let resolver = Image::new(
            self.registry.clone(),
            crate::settings().manager.image_tag_suffix.clone(),
        );
        crate::orchestrator::registry::resolve_digest(&resolver, &workload.image).await
    }

    async fn refresh(&self, workload: &ApiWorkload) -> Option<OrchestratorContainer> {
        // Remove the current container if needed
        let container = self.get(workload).await;
        if container.is_some() {
            let _ = self.remove(&container.unwrap()).await;
        }
        // Deploy the new one
        self.deploy(workload).await
    }

    async fn deploy(&self, workload: &ApiWorkload) -> Option<OrchestratorContainer> {
        let image = Image::new(
            self.registry.clone(),
            crate::settings().manager.image_tag_suffix.clone(),
        )
        .build_name(workload.image.clone());

        // Create the container
        let container_env_variables = workload
            .container_envs()
            .into_iter()
            .map(|config| format!("{}={}", config.key, config.value))
            .collect::<Vec<String>>();
        let labels = self.labels(workload);
        let host_config = build_host_config(
            self.options.as_ref(),
            self.engine,
            ensure_proxy_ca_file(workload),
        );

        let config = ContainerCreateBody {
            image: Some(image),
            env: Some(container_env_variables),
            labels: Some(labels),
            host_config: Some(host_config),
            ..Default::default()
        };

        let create_response = self
            .docker
            .create_container(
                Some(CreateContainerOptions {
                    name: Some(workload.container_name()),
                    ..Default::default()
                }),
                config,
            )
            .await;
        match create_response {
            Ok(_) => {}
            Err(err) => {
                error!(error = err.to_string(), "Error creating container");
            }
        }

        // Get the created workload
        let created = self.get(workload).await;
        // Start the container if needed
        let is_starting = workload.requested_status.clone().eq("starting");
        if is_starting
            && let Some(container) = &created
        {
            self.start(container, workload).await;
        }
        // Return the created container
        created
    }

    async fn logs(
        &self,
        container: &OrchestratorContainer,
        workload: &ApiWorkload,
    ) -> Option<Vec<String>> {
        let opts = Some(LogsOptions {
            follow: false,
            stdout: true,
            stderr: true,
            tail: "100".to_string(),
            ..Default::default()
        });
        let logs = self.docker.logs(workload.container_name().as_str(), opts);
        let mut logs_content = Vec::new();
        let result = logs
            .try_for_each(|log| {
                logs_content.push(log.to_string());
                future::ok(())
            })
            .await;
        match result {
            Ok(_) => {
                // A recreated container (refresh, rename) starts with empty logs: keep
                // the last lines of the container it replaced
                let previous =
                    self.log_history
                        .record(&workload.id, &container.id, &logs_content);
                Some(with_previous_logs(previous, "container", logs_content))
            }
            Err(err) => {
                error!(
                    name = workload.container_name(),
                    error = err.to_string(),
                    "Could not fetch container logs"
                );
                None
            }
        }
    }

    fn state_converter(&self, container: &OrchestratorContainer) -> WorkloadStatus {
        match container.state.as_str() {
            "running" => WorkloadStatus::Started,
            _ => WorkloadStatus::Stopped,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_entries_keep_values_containing_equal_signs() {
        let envs = DockerOrchestrator::convert_labels(vec![
            "OPENCTI_CONFIG_HASH=abc".to_string(),
            "TOKEN=dGVzdA==".to_string(),
            "EMPTY=".to_string(),
            "MALFORMED".to_string(),
        ]);
        assert_eq!(envs.get("OPENCTI_CONFIG_HASH").map(String::as_str), Some("abc"));
        assert_eq!(envs.get("TOKEN").map(String::as_str), Some("dGVzdA=="));
        assert_eq!(envs.get("EMPTY").map(String::as_str), Some(""));
        assert!(!envs.contains_key("MALFORMED"));
    }

    #[test]
    fn container_names_are_normalized_without_panicking() {
        assert_eq!(DockerOrchestrator::normalize_name(Some("/connector".into())), "connector");
        assert_eq!(DockerOrchestrator::normalize_name(Some("connector".into())), "connector");
        assert_eq!(DockerOrchestrator::normalize_name(None), "");
    }

    #[test]
    fn podman_inspect_with_internal_stopped_state_maps_to_a_stopped_workload() {
        let inspect: compat::ContainerInspect = serde_json::from_str(
            r#"{"Id":"abc","Name":"/connector-a","RestartCount":4,
                "State":{"Status":"stopped","StartedAt":"2026-10-21T10:00:00Z"},
                "Config":{"Env":["OPENCTI_CONFIG_HASH=h1","container=podman"],
                          "Labels":{"opencti-connector-id":"A","opencti-manager":"m"}}}"#,
        )
        .unwrap();

        let container = container_from_inspect(inspect);

        assert_eq!(container.id, "abc");
        assert_eq!(container.name, "connector-a");
        assert_eq!(container.state, "exited");
        assert_eq!(container.restart_count, 4);
        assert_eq!(container.started_at.as_deref(), Some("2026-10-21T10:00:00Z"));
        assert_eq!(container.extract_config_hash(), "h1");
        assert_eq!(container.extract_workload_id(), "A");
    }

    #[test]
    fn inspect_reports_the_image_id_as_digest_and_repo_digests_win() {
        let id = "sha256:fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
        let digest = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let inspect: compat::ContainerInspect = serde_json::from_str(&format!(
            r#"{{"Id":"abc","Name":"/connector-a","Image":"{}","State":{{"Status":"running"}}}}"#,
            id
        ))
        .unwrap();
        assert_eq!(container_from_inspect(inspect).image_digest.as_deref(), Some(id));

        let image: compat::ImageInspect = serde_json::from_str(&format!(
            r#"{{"RepoDigests":["openaev/injector-nmap@{}"]}}"#,
            digest
        ))
        .unwrap();
        assert_eq!(
            running_image_digest(&image.repo_digests.unwrap(), Some(id)).as_deref(),
            Some(digest)
        );
    }

    #[test]
    fn podman_inspect_without_labels_is_an_unmanaged_container() {
        let inspect: compat::ContainerInspect =
            serde_json::from_str(r#"{"Id":"abc","Name":"/manual","State":null,"Config":{"Labels":null}}"#)
                .unwrap();
        let container = container_from_inspect(inspect);
        assert!(!container.is_managed());
        assert_eq!(container.state, "");
        assert_eq!(container.restart_count, 0);
    }

    #[test]
    fn podman_summary_maps_name_state_and_labels() {
        let summary: compat::ContainerSummary = serde_json::from_str(
            r#"{"Id":"def","Names":["/connector-b"],"State":"stopped","Labels":{"opencti-connector-id":"B"}}"#,
        )
        .unwrap();
        let container = container_from_summary(summary);
        assert_eq!(container.name, "connector-b");
        assert_eq!(container.state, "exited");
        assert_eq!(container.extract_workload_id(), "B");
    }

    fn proxy_ca_bind(engine: ContainerEngine) -> Vec<String> {
        build_host_config(None, engine, Some("/tmp/ca.crt".to_string()))
            .binds
            .expect("proxy CA bind")
    }

    #[test]
    fn proxy_ca_bind_is_relabeled_for_selinux_with_podman_only() {
        assert_eq!(
            proxy_ca_bind(ContainerEngine::Podman),
            vec![format!("/tmp/ca.crt:{}:ro,z", PROXY_CA_CERT_MOUNT_PATH)]
        );
        assert_eq!(
            proxy_ca_bind(ContainerEngine::Docker),
            vec![format!("/tmp/ca.crt:{}:ro", PROXY_CA_CERT_MOUNT_PATH)]
        );
    }

    #[test]
    fn host_config_applies_daemon_options() {
        let options = DockerOptions {
            network_mode: Some("bridge".into()),
            privileged: Some(false),
            cap_drop: Some(vec!["ALL".into()]),
            shm_size: Some(64),
            ulimits: Some(vec![
                HashMap::from([
                    ("name".to_string(), serde_json::json!("nofile")),
                    ("soft".to_string(), serde_json::json!(1024)),
                    ("hard".to_string(), serde_json::json!(2048)),
                ]),
                HashMap::from([("name".to_string(), serde_json::json!("incomplete"))]),
            ]),
            ..Default::default()
        };

        let host_config = build_host_config(Some(&options), ContainerEngine::Podman, None);

        assert_eq!(host_config.network_mode.as_deref(), Some("bridge"));
        assert_eq!(host_config.privileged, Some(false));
        assert_eq!(host_config.cap_drop, Some(vec!["ALL".to_string()]));
        assert_eq!(host_config.shm_size, Some(64));
        let ulimits = host_config.ulimits.expect("ulimits");
        assert_eq!(ulimits.len(), 1, "incomplete ulimits are skipped");
        assert_eq!(ulimits[0].name.as_deref(), Some("nofile"));
        assert!(host_config.binds.is_none());
        assert!(build_host_config(None, ContainerEngine::Docker, None).network_mode.is_none());
    }

    #[test]
    fn docker_host_selects_the_socket_when_config_has_no_socket_path() {
        let endpoint = resolve_docker_endpoint(
            None,
            Some("unix:///home/user/.colima/default/docker.sock"),
        );
        assert_eq!(endpoint, "/home/user/.colima/default/docker.sock");
    }

    #[test]
    fn configured_socket_path_wins_over_docker_host() {
        let endpoint = resolve_docker_endpoint(
            Some("/run/custom.sock"),
            Some("unix:///home/user/.colima/default/docker.sock"),
        );
        assert_eq!(endpoint, "/run/custom.sock");
    }

    #[test]
    fn unset_docker_host_uses_the_default_socket() {
        assert_eq!(resolve_docker_endpoint(None, None), default_docker_socket());
    }

    #[tokio::test]
    async fn docker_host_regression_remote_private_pull_sends_base64url_auth() {
        use base64::{Engine, engine::general_purpose::URL_SAFE};
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = format!("tcp://{}", listener.local_addr().unwrap());
        let endpoint = resolve_docker_endpoint(None, Some(&host));
        let orchestrator = DockerOrchestrator::with_engine(
            connect_docker_client(&endpoint).unwrap(),
            ContainerEngine::Docker,
            None,
            None,
            None,
        );
        let credentials = DockerCredentials {
            username: Some("xtm-it".into()),
            password: Some("Xtm?Composer~Test>2026!".into()),
            email: Some("it@example.com".into()),
            serveraddress: Some("localhost:5000".into()),
            ..Default::default()
        };
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut stream).lines();
            let request = lines.next_line().await.unwrap().unwrap();
            assert!(request.starts_with("POST ") && request.contains("/images/create?"));
            let mut auth = None;
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("x-registry-auth")
                {
                    auth = Some(value.trim().to_owned());
                }
            }
            let decoded = URL_SAFE.decode(auth.expect("registry auth header")).unwrap();
            let auth: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
            assert_eq!(auth["username"], "xtm-it");
            assert_eq!(auth["password"], "Xtm?Composer~Test>2026!");
            assert_eq!(auth["serveraddress"], "localhost:5000");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            let (result, ()) = tokio::join!(
                orchestrator.pull_image("localhost:5000/private/image:latest", Some(credentials)),
                server,
            );
            result.unwrap();
        })
        .await
        .unwrap();
    }

    #[test]
    fn tcp_docker_host_is_kept_as_a_url() {
        assert_eq!(
            resolve_docker_endpoint(None, Some("tcp://127.0.0.1:2375")),
            "tcp://127.0.0.1:2375"
        );
    }
}
