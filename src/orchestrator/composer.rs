use crate::api::{ApiWorkload, ComposerApi, RequestedStatus, WorkloadStatus};
use crate::orchestrator::{ImagePullError, Orchestrator, OrchestratorContainer};
use std::collections::HashMap;
use std::str::FromStr;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// Detects a workload **name collision**: the container fetched by name for this
/// workload carries a workload id label that belongs to a *different*
/// workload. This happens when two workloads share the same name (which the platform is
/// meant to forbid) — the orchestrator looks a deployment up by name and returns the
/// wrong one, later surfacing as an obscure Kubernetes
/// "`selector` does not match template `labels`" error.
///
/// A container without the label is a collision too: the composer has always
/// labeled what it deploys, so it was created by someone else (e.g. a workload
/// deployed by hand) and must not be reconciled, let alone refreshed.
///
/// Returns the mismatched workload id found on the container (or `<unlabeled>`)
/// when a collision is present, or `None` when the ids match.
fn detect_workload_id_mismatch(
    container: &OrchestratorContainer,
    workload_id: &str,
) -> Option<String> {
    match container.workload_id() {
        Some(found) if found != workload_id => Some(found.clone()),
        Some(_) => None,
        None => Some("<unlabeled>".to_string()),
    }
}

/// Returns true when logs are due for this workload, and marks them as pushed.
/// Each workload has its own schedule: a single shared timer would let only the
/// first workload of each cycle report its logs. A workload seen for the first
/// time reports after one full schedule, as at startup.
fn logs_due(
    log_ticks: &mut HashMap<String, Instant>,
    workload_id: &str,
    schedule: Duration,
) -> bool {
    let now = Instant::now();
    let last = log_ticks.entry(workload_id.to_string()).or_insert(now);
    if now.duration_since(*last) >= schedule {
        *last = now;
        true
    } else {
        false
    }
}

/// How often the health metrics of a running workload are reported.
const HEALTH_SCHEDULE: Duration = Duration::from_secs(30);

/// Last health report sent for one workload: when, and for which container run.
#[derive(Clone, Debug)]
pub struct HealthTick {
    at: Instant,
    container_id: String,
    started_at: String,
}

/// Returns true when the health metrics of this running workload are due, and
/// marks them as reported. Each workload has its own schedule: a single shared
/// timer let only the first running workload of each cycle report its health.
/// A report is due at once when the workload was never reported, when it just
/// started, or when its container changed since the last report (a refresh
/// recreates the container, an in-place restart sets a new start time), so the
/// platform never keeps the start time and restart count of an earlier container.
fn health_due(
    health_ticks: &mut HashMap<String, HealthTick>,
    workload_id: &str,
    container: &OrchestratorContainer,
    started_at: &str,
    just_started: bool,
    schedule: Duration,
) -> bool {
    let now = Instant::now();
    let due = match health_ticks.get(workload_id) {
        None => true,
        Some(last) => {
            just_started
                || last.container_id != container.id
                || last.started_at != started_at
                || now.duration_since(last.at) >= schedule
        }
    };
    if due {
        health_ticks.insert(
            workload_id.to_string(),
            HealthTick {
                at: now,
                container_id: container.id.clone(),
                started_at: started_at.to_string(),
            },
        );
    }
    due
}

/// Returns true when the image of this workload is due for a registry lookup,
/// and marks it as looked up: at most one lookup per workload per interval, the
/// first one at once. An interval of zero disables the lookups.
fn image_lookup_due(
    image_ticks: &mut HashMap<String, Instant>,
    workload_id: &str,
    interval: Duration,
) -> bool {
    if interval.is_zero() {
        return false;
    }
    let now = Instant::now();
    match image_ticks.get(workload_id) {
        Some(last) if now.duration_since(*last) < interval => false,
        _ => {
            image_ticks.insert(workload_id.to_string(), now);
            true
        }
    }
}

/// Redeploys a workload on a moving tag (`:rolling`, `:latest`) whose tag points
/// to another image than the one it runs (#237). The configuration hash only
/// changes with the configuration, so nothing else would roll it. Returns the
/// message for the platform when the workload was redeployed or could not be.
async fn update_moving_image(
    orchestrator: &Box<dyn Orchestrator + Send + Sync>,
    workload: &ApiWorkload,
    container: &OrchestratorContainer,
) -> Option<String> {
    // The digest the workload runs, read for the health report (#233)
    let running = container.image_digest.as_deref()?;
    let resolved = match orchestrator.resolve_image_digest(workload).await {
        Ok(Some(digest)) => digest,
        Ok(None) => return None,
        Err(error) => {
            warn!(
                id = workload.id,
                image = workload.image,
                error = error,
                "Cannot read the digest of the workload image in its registry, the running workload is kept"
            );
            return None;
        }
    };
    if resolved == running {
        return None;
    }
    info!(
        id = workload.id,
        image = workload.image,
        running = running,
        resolved = resolved,
        "New image pushed under the workload tag, redeploying"
    );
    // Pull first: a missing image must not replace the running deployment
    if let Err(err) = orchestrator.pull(workload).await {
        return Some(image_pull_message(
            "Connector not updated, the previous deployment is kept",
            &err,
        ));
    }
    orchestrator.refresh_image(workload, &resolved).await;
    Some(format!(
        "[XTM Composer] Image updated: {} -> {}",
        running, resolved
    ))
}

/// Returns true when the workload configuration could not be fully decrypted.
/// Such a configuration must never be deployed: the undecryptable secrets
/// would be written as blanks, breaking workloads that were working fine.
/// The existing deployment (if any) is left untouched until decryption works.
fn refuse_incomplete_configuration(workload: &ApiWorkload, action: &str) -> bool {
    if workload.undecryptable_keys.is_empty() {
        return false;
    }
    error!(
        id = workload.id,
        name = workload.name,
        keys = ?workload.undecryptable_keys,
        "Refusing to {} connector: some encrypted configuration values cannot be decrypted (check manager.credentials_key matches the key registered in the platform)",
        action
    );
    true
}

/// Message telling the platform that the image of the workload cannot be pulled.
fn image_pull_message(outcome: &str, err: &ImagePullError) -> String {
    format!(
        "[XTM Composer] {}: the image \"{}\" cannot be pulled: {}",
        outcome, err.image, err.error
    )
}

/// Refreshes a workload whose configuration changed on the image its tag points
/// to now. On a moving tag (`:rolling`, `:latest`) the resolved digest is pinned:
/// a plain refresh would put the bare tag back in the deployment, and a node that
/// cached an older image under that tag would start the old image with the new
/// configuration. When the registry cannot be read, the plain refresh is kept.
async fn refresh_on_current_image(
    orchestrator: &Box<dyn Orchestrator + Send + Sync>,
    workload: &ApiWorkload,
) {
    match orchestrator.resolve_image_digest(workload).await {
        Ok(Some(digest)) => {
            orchestrator.refresh_image(workload, &digest).await;
        }
        Ok(None) => {
            orchestrator.refresh(workload).await;
        }
        Err(error) => {
            warn!(
                id = workload.id,
                image = workload.image,
                error = error,
                "Cannot read the digest of the workload image in its registry, refreshing on the tag"
            );
            orchestrator.refresh(workload).await;
        }
    }
}

async fn orchestrate_missing(
    log_ticks: &mut HashMap<String, Instant>,
    orchestrator: &Box<dyn Orchestrator + Send + Sync>,
    api: &Box<dyn ComposerApi + Send + Sync>,
    workload: &ApiWorkload,
) {
    // Workload is not provisioned, deploy the images
    if refuse_incomplete_configuration(workload, "deploy") {
        return;
    }
    let id = workload.id.clone();
    if let Err(err) = orchestrator.pull(workload).await {
        error!(
            id = id,
            image = err.image,
            error = err.error,
            "Cannot pull the workload image, deployment canceled"
        );
        // No deployment runs the workload
        if workload.current_status.as_deref() == Some("started") {
            api.patch_status(id.clone(), WorkloadStatus::Stopped).await;
        }
        if logs_due(log_ticks, &id, api.post_logs_schedule()) {
            let message = image_pull_message("Connector not deployed", &err);
            api.patch_logs(id, vec![message]).await;
        }
        return;
    }
    info!(id = id, "Deploying the container");
    let deploy_action = orchestrator.deploy(workload).await;
    match deploy_action {
        // Update the workload status
        Some(_) => {
            api.patch_status(id, WorkloadStatus::Stopped).await;
        }
        None => {
            warn!(id = id, "Deployment canceled");
        }
    }
}

async fn orchestrate_existing(
    log_ticks: &mut HashMap<String, Instant>,
    health_ticks: &mut HashMap<String, HealthTick>,
    image_ticks: &mut HashMap<String, Instant>,
    image_update_interval: Duration,
    orchestrator: &Box<dyn Orchestrator + Send + Sync>,
    api: &Box<dyn ComposerApi + Send + Sync>,
    workload: &ApiWorkload,
    container: OrchestratorContainer,
) {
    // Workload is provisioned
    let workload_id = workload.id.clone();
    let current_status_fetch = workload.current_status.clone().unwrap_or("stopped".into()); // Default current to created
    let workload_status = WorkloadStatus::from_str(current_status_fetch.as_str()).unwrap();
    let requested_status_fetch = workload.requested_status.clone();
    let container_status = orchestrator.state_converter(&container);
    // Check for reboot loop and send health metrics
    let is_in_reboot_loop = container.is_in_reboot_loop();
    let final_status = if is_in_reboot_loop {
        warn!(
            id = workload_id,
            restart_count = container.restart_count,
            "Reboot loop detected"
        );
        // For now, we still report it as Started but with a warning log
        // In the future, we could add a new status like WorkloadStatus::Critical
        container_status
    } else {
        container_status
    };

    // Update the workload status if needed
    let container_status_not_aligned = final_status != workload_status;

    // Detect if workload just started
    let just_started = container_status_not_aligned
        && final_status == WorkloadStatus::Started
        && workload_status == WorkloadStatus::Stopped;

    // Send the health metrics of a running workload on its own schedule, and at
    // once when it just started or its container changed (see health_due)
    if final_status == WorkloadStatus::Started {
        if let Some(started_at) = &container.started_at {
            if health_due(
                health_ticks,
                &workload_id,
                &container,
                started_at,
                just_started,
                HEALTH_SCHEDULE,
            ) {
                info!(id = workload_id, "Reporting health metrics");
                api.patch_health(
                    workload_id.clone(),
                    container.restart_count,
                    started_at.clone(),
                    is_in_reboot_loop,
                    container.image_digest.clone(),
                    container.last_termination.clone(),
                )
                .await;
            }
        }
    }
    if container_status_not_aligned {
        api.patch_status(workload.id.clone(), final_status).await;
        info!(id = workload_id, "Patch status");
    }
    // Messages of the composer, pushed to the platform with the workload logs
    let mut composer_logs = Vec::new();
    // In case of platform upgrade, we need to align all deployed workloads
    let requested_workload_hash = workload.contract_hash.clone();
    let current_container_hash = container.extract_config_hash();
    let configuration_changed = !requested_workload_hash.eq(current_container_hash);
    if configuration_changed && !refuse_incomplete_configuration(workload, "refresh") {
        // Versions are not aligned
        info!(
            id = workload_id,
            hash = requested_workload_hash,
            "Refreshing"
        );
        // Pull first: a missing image must not replace the running deployment
        match orchestrator.pull(workload).await {
            Ok(()) => {
                refresh_on_current_image(orchestrator, workload).await;
            }
            Err(err) => {
                error!(
                    id = workload_id,
                    image = err.image,
                    error = err.error,
                    "Cannot pull the workload image, refresh canceled"
                );
                composer_logs.push(image_pull_message(
                    "Connector not updated, the previous deployment is kept",
                    &err,
                ));
            }
        }
    } else if !configuration_changed
        && container_status == WorkloadStatus::Started
        && container.image_pull_error.is_none()
        && workload.undecryptable_keys.is_empty()
        && image_lookup_due(image_ticks, &workload_id, image_update_interval)
    {
        // Same configuration: follow a new image pushed under a moving tag
        if let Some(message) = update_moving_image(orchestrator, workload, &container).await {
            composer_logs.push(message);
        }
    }
    // How the previous run ended, so an OOM kill or a crash is visible on the
    // platform even after the container restarted (a clean stop is not reported)
    if let Some(termination) = &container.last_termination {
        if container.restart_count > 0 || termination.exit_code.unwrap_or(0) != 0 {
            composer_logs.push(termination.log_line());
        }
    }
    if let Some(err) = &container.image_pull_error {
        // During a rolling update, the previous deployment keeps running
        let outcome = if container_status == WorkloadStatus::Started {
            "Connector not updated, the previous deployment is kept"
        } else {
            "Connector waiting for its image"
        };
        composer_logs.push(image_pull_message(outcome, err));
    }
    // Align existing and requested status
    let requested_status = RequestedStatus::from_str(requested_status_fetch.as_str()).unwrap();
    match (requested_status, container_status) {
        // A deployment waiting for its image is not running, but it still has to be
        // scaled down so that it does not start once the image is available
        (RequestedStatus::Stopping, status)
            if status == WorkloadStatus::Started || container.image_pull_error.is_some() =>
        {
            info!(id = workload_id, "Stopping");
            orchestrator.stop(&container, workload).await;
        }
        // Starting again does not bring the missing image
        (RequestedStatus::Starting, WorkloadStatus::Stopped)
            if container.image_pull_error.is_none() =>
        {
            info!(id = workload_id, "Starting");
            orchestrator.start(&container, workload).await;
        }
        _ => {
            info!(id = workload_id, "Nothing to execute");
        }
    }
    // Get latest logs and update the platform on the logs schedule
    if logs_due(log_ticks, &workload_id, api.post_logs_schedule()) {
        let workload_logs = orchestrator.logs(&container, workload).await;
        if workload_logs.is_some() || !composer_logs.is_empty() {
            let mut logs = workload_logs.unwrap_or_default();
            logs.extend(composer_logs);
            info!(id = workload_id, "Reporting logs");
            api.patch_logs(workload_id, logs).await;
        }
    }
}

pub async fn orchestrate(
    log_ticks: &mut HashMap<String, Instant>,
    health_ticks: &mut HashMap<String, HealthTick>,
    image_ticks: &mut HashMap<String, Instant>,
    orchestrator: &Box<dyn Orchestrator + Send + Sync>,
    api: &Box<dyn ComposerApi + Send + Sync>,
) {
    let image_update_interval =
        Duration::from_secs(crate::settings().manager.image_update_interval);
    orchestrate_with_image_interval(
        log_ticks,
        health_ticks,
        image_ticks,
        image_update_interval,
        orchestrator,
        api,
    )
    .await
}

async fn orchestrate_with_image_interval(
    log_ticks: &mut HashMap<String, Instant>,
    health_ticks: &mut HashMap<String, HealthTick>,
    image_ticks: &mut HashMap<String, Instant>,
    image_update_interval: Duration,
    orchestrator: &Box<dyn Orchestrator + Send + Sync>,
    api: &Box<dyn ComposerApi + Send + Sync>,
) {
    // Get the current definitions from the platform
    let workloads_response = api.workloads().await;
    if workloads_response.is_some() {
        // First round trip to instantiate and control if needed
        let workloads = workloads_response.unwrap();
        // Iter on each definition and check alignment between the status and the container
        for workload in &workloads {
            // Get current containers in the orchestrator
            let container_get = orchestrator.get(workload).await;
            match container_get {
                Some(container) => {
                    // Surface workload name collisions clearly: if the container we
                    // got back by name belongs to a different workload id, two
                    // workloads likely share the same name (the platform should forbid
                    // this). Without this, the only symptom is an obscure Kubernetes
                    // selector-mismatch error.
                    // The deployment belongs to another workload, so don't reconcile
                    // it (refresh/start/stop) for this one. If it is an orphan of this
                    // manager, the cleanup below removes it and the workload gets
                    // deployed on the next cycle; otherwise (another manager's, or
                    // unlabeled, e.g. deployed by hand) it is left untouched.
                    if let Some(found_id) = detect_workload_id_mismatch(&container, &workload.id) {
                        error!(
                            name = workload.name,
                            expected_id = workload.id,
                            found_id = found_id,
                            "Connector name collision detected: an existing deployment with this name belongs to a different connector id (duplicate connector name?), skipping"
                        );
                        // The workload is stuck until the clash is resolved: tell the
                        // platform, not only the manager logs.
                        if logs_due(log_ticks, &workload.id, api.post_logs_schedule()) {
                            let message = format!(
                                "[XTM Composer] Connector not deployed: a deployment named \"{}\" already exists and belongs to another owner ({}). Rename this connector or remove that deployment.",
                                orchestrator.workload_name(workload),
                                found_id
                            );
                            api.patch_logs(workload.id.clone(), vec![message]).await;
                        }
                        continue;
                    }
                    orchestrate_existing(
                        log_ticks,
                        health_ticks,
                        image_ticks,
                        image_update_interval,
                        orchestrator,
                        api,
                        workload,
                        container,
                    )
                    .await
                }
                None => orchestrate_missing(log_ticks, orchestrator, api, workload).await,
            }
        }
        // Iter on each existing container to clean the containers
        let workloads_by_id: HashMap<String, ApiWorkload> = workloads
            .iter()
            .map(|n| (n.id.clone(), n.clone()))
            .collect();
        log_ticks.retain(|id, _| workloads_by_id.contains_key(id));
        health_ticks.retain(|id, _| workloads_by_id.contains_key(id));
        image_ticks.retain(|id, _| workloads_by_id.contains_key(id));
        let platform = api.platform();
        let existing_containers = orchestrator.list().await;
        for container in existing_containers {
            let container_platform = container.platform().map(|value| value.as_str());
            // Only skip containers explicitly belonging to another platform
            if container_platform.is_some() && container_platform != Some(platform) {
                continue;
            }
            let workload_id = container.extract_workload_id();
            match workloads_by_id.get(&workload_id) {
                None => {
                    // Workload no longer exists — remove the orphaned container
                    orchestrator.remove(&container).await;
                }
                Some(workload) => {
                    // Workload still exists but the deployment name may be stale
                    // after a connector instance name change while the workload ID
                    // remains the same. Remove the old deployment so the next
                    // orchestration cycle deploys with the correct name.
                    let expected_name = orchestrator.workload_name(workload);
                    if container.name != expected_name {
                        orchestrator.remove(&container).await;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ApiContractConfig;
    use crate::config::settings::Daemon;
    use crate::orchestrator::{
        ENV_CONFIG_HASH, LABEL_MANAGER, LABEL_PLATFORM, LABEL_WORKLOAD_ID, LEGACY_LABEL_MANAGER,
        build_labels, config_hash_entries,
    };
    use std::sync::{Arc, Mutex};

    fn workload(id: &str) -> ApiWorkload {
        ApiWorkload {
            id: id.to_string(),
            platform: "opencti".to_string(),
            name: format!("connector-{id}"),
            image: "ghcr.io/acme/test:latest".to_string(),
            contract_hash: format!("hash-{id}"),
            current_status: Some("stopped".to_string()),
            requested_status: "stopping".to_string(),
            contract_configuration: Vec::<ApiContractConfig>::new(),
            undecryptable_keys: vec![],
        }
    }

    /// Container as deployed by this version: current and legacy keys.
    fn managed_container(id: &str, platform: &str) -> OrchestratorContainer {
        let mut owner = workload(id);
        owner.platform = platform.to_string();
        let labels = build_labels("shared-manager", &owner);
        let envs: HashMap<String, String> = config_hash_entries(&owner.contract_hash)
            .into_iter()
            .collect();

        OrchestratorContainer {
            id: format!("container-{id}"),
            name: format!("connector-{}", id.to_lowercase()),
            state: "exited".to_string(),
            labels,
            envs,
            restart_count: 0,
            started_at: None,
            image_pull_error: None,
            image_digest: None,
            last_termination: None,
        }
    }

    /// Container deployed by a composer older than the platform label.
    fn legacy_container(id: &str) -> OrchestratorContainer {
        let mut labels = HashMap::new();
        labels.insert("opencti-manager".to_string(), "shared-manager".to_string());
        labels.insert("opencti-connector-id".to_string(), id.to_string());

        let mut envs = HashMap::new();
        envs.insert("OPENCTI_CONFIG_HASH".to_string(), format!("hash-{id}"));

        OrchestratorContainer {
            id: format!("container-{id}"),
            name: format!("connector-{}", id.to_lowercase()),
            state: "exited".to_string(),
            labels,
            envs,
            restart_count: 0,
            started_at: None,
            image_pull_error: None,
            image_digest: None,
            last_termination: None,
        }
    }

    /// Container carrying only the current (xtm-*) keys, as deployed once the
    /// legacy keys are no longer written.
    fn current_container(id: &str, platform: &str) -> OrchestratorContainer {
        let mut labels = HashMap::new();
        labels.insert(LABEL_MANAGER.to_string(), "shared-manager".to_string());
        labels.insert(LABEL_WORKLOAD_ID.to_string(), id.to_string());
        labels.insert(LABEL_PLATFORM.to_string(), platform.to_string());

        let mut envs = HashMap::new();
        envs.insert(ENV_CONFIG_HASH.to_string(), format!("hash-{id}"));

        OrchestratorContainer {
            id: format!("container-{id}"),
            name: format!("connector-{}", id.to_lowercase()),
            state: "exited".to_string(),
            labels,
            envs,
            restart_count: 0,
            started_at: None,
            image_pull_error: None,
            image_digest: None,
            last_termination: None,
        }
    }

    fn set_config_hash(container: &mut OrchestratorContainer, hash: &str) {
        container.envs.extend(config_hash_entries(hash));
    }

    fn remove_manager_labels(container: &mut OrchestratorContainer) {
        container.labels.remove(LABEL_MANAGER);
        container.labels.remove(LEGACY_LABEL_MANAGER);
    }

    struct FakeApi {
        workloads: Vec<ApiWorkload>,
        pushed_logs: Arc<Mutex<Vec<(String, Vec<String>)>>>,
        patched_statuses: Arc<Mutex<Vec<(String, WorkloadStatus)>>>,
        /// (workload id, started_at) of every health report
        patched_health: Arc<Mutex<Vec<(String, String)>>>,
        /// last termination of every health report
        patched_terminations: Arc<Mutex<Vec<Option<crate::orchestrator::ContainerTermination>>>>,
    }

    impl FakeApi {
        fn new(workloads: Vec<ApiWorkload>) -> Self {
            Self {
                workloads,
                pushed_logs: Arc::new(Mutex::new(Vec::new())),
                patched_statuses: Arc::new(Mutex::new(Vec::new())),
                patched_health: Arc::new(Mutex::new(Vec::new())),
                patched_terminations: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait::async_trait]
    impl ComposerApi for FakeApi {
        fn daemon(&self) -> &Daemon {
            unimplemented!()
        }

        fn platform(&self) -> &'static str {
            "opencti"
        }

        fn post_logs_schedule(&self) -> Duration {
            Duration::from_secs(3600)
        }

        async fn version(&self) -> Option<String> {
            unimplemented!()
        }

        async fn ping_alive(&self) -> Option<String> {
            unimplemented!()
        }

        async fn register(&self) -> () {
            unimplemented!()
        }

        async fn workloads(&self) -> Option<Vec<ApiWorkload>> {
            Some(self.workloads.clone())
        }

        async fn patch_status(&self, id: String, status: WorkloadStatus) -> Option<ApiWorkload> {
            self.patched_statuses
                .lock()
                .expect("mutex should not be poisoned")
                .push((id, status));
            None
        }

        async fn patch_logs(&self, id: String, logs: Vec<String>) -> Option<String> {
            self.pushed_logs
                .lock()
                .expect("mutex should not be poisoned")
                .push((id, logs));
            None
        }

        async fn patch_health(
            &self,
            id: String,
            _restart_count: u32,
            started_at: String,
            _is_in_reboot_loop: bool,
            _image_digest: Option<String>,
            last_termination: Option<crate::orchestrator::ContainerTermination>,
        ) -> Option<String> {
            self.patched_terminations
                .lock()
                .expect("mutex should not be poisoned")
                .push(last_termination);
            self.patched_health
                .lock()
                .expect("mutex should not be poisoned")
                .push((id, started_at));
            None
        }
    }

    struct FakeOrchestrator {
        containers: Vec<OrchestratorContainer>,
        removed_ids: Arc<Mutex<Vec<String>>>,
        actions: Arc<Mutex<Vec<String>>>,
        /// Workloads whose image cannot be pulled
        unpullable: Vec<String>,
        /// Digest each workload's tag points to in its registry (none: not moving)
        resolved_digests: HashMap<String, Result<Option<String>, String>>,
        /// Registry lookups made, by workload id
        lookups: Arc<Mutex<Vec<String>>>,
    }

    impl FakeOrchestrator {
        fn new(
            containers: Vec<OrchestratorContainer>,
            removed_ids: Arc<Mutex<Vec<String>>>,
        ) -> Self {
            Self {
                containers,
                removed_ids,
                actions: Arc::new(Mutex::new(Vec::new())),
                unpullable: Vec::new(),
                resolved_digests: HashMap::new(),
                lookups: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn record(&self, action: &str, workload: &ApiWorkload) {
            self.actions
                .lock()
                .expect("mutex should not be poisoned")
                .push(format!("{action}:{}", workload.id));
        }
    }

    #[async_trait::async_trait]
    impl Orchestrator for FakeOrchestrator {
        async fn get(&self, workload: &ApiWorkload) -> Option<OrchestratorContainer> {
            // Real orchestrators look containers up by name, which is what makes
            // name collisions possible.
            self.containers
                .iter()
                .find(|container| container.name == workload.container_name())
                .cloned()
        }

        async fn list(&self) -> Vec<OrchestratorContainer> {
            // Real orchestrators only list containers labeled with the manager.
            self.containers
                .iter()
                .filter(|container| {
                    container.labels.contains_key(LABEL_MANAGER)
                        || container.labels.contains_key(LEGACY_LABEL_MANAGER)
                })
                .cloned()
                .collect()
        }

        async fn start(&self, _container: &OrchestratorContainer, workload: &ApiWorkload) -> () {
            self.record("start", workload);
        }

        async fn stop(&self, _container: &OrchestratorContainer, workload: &ApiWorkload) -> () {
            self.record("stop", workload);
        }

        async fn remove(&self, container: &OrchestratorContainer) -> () {
            self.removed_ids
                .lock()
                .expect("mutex should not be poisoned")
                .push(container.extract_workload_id());
        }

        async fn pull(&self, workload: &ApiWorkload) -> Result<(), ImagePullError> {
            if self.unpullable.contains(&workload.id) {
                return Err(ImagePullError {
                    image: workload.image.clone(),
                    error: "manifest unknown".to_string(),
                });
            }
            Ok(())
        }

        async fn refresh(&self, workload: &ApiWorkload) -> Option<OrchestratorContainer> {
            self.record("refresh", workload);
            None
        }

        async fn resolve_image_digest(
            &self,
            workload: &ApiWorkload,
        ) -> Result<Option<String>, String> {
            self.lookups
                .lock()
                .expect("mutex should not be poisoned")
                .push(workload.id.clone());
            self.resolved_digests
                .get(&workload.id)
                .cloned()
                .unwrap_or(Ok(None))
        }

        async fn refresh_image(
            &self,
            workload: &ApiWorkload,
            digest: &str,
        ) -> Option<OrchestratorContainer> {
            self.record(&format!("refresh_image@{digest}"), workload);
            None
        }

        async fn deploy(&self, workload: &ApiWorkload) -> Option<OrchestratorContainer> {
            self.record("deploy", workload);
            None
        }

        async fn logs(
            &self,
            _container: &OrchestratorContainer,
            _workload: &ApiWorkload,
        ) -> Option<Vec<String>> {
            Some(vec!["connector log line".to_string()])
        }

        fn state_converter(&self, container: &OrchestratorContainer) -> WorkloadStatus {
            if container.state == "running" {
                WorkloadStatus::Started
            } else {
                WorkloadStatus::Stopped
            }
        }
    }

    #[tokio::test]
    async fn cleanup_does_not_delete_other_platform_workloads_in_shared_mode() {
        let all_containers = vec![
            managed_container("A", "opencti"),
            managed_container("B", "opencti"),
            managed_container("C", "opencti"),
            managed_container("X", "openaev"),
            managed_container("Y", "openaev"),
        ];

        let removed_ids = Arc::new(Mutex::new(Vec::new()));
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            all_containers,
            Arc::clone(&removed_ids),
        ));
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(FakeApi::new(vec![
            workload("A"),
            workload("B"),
            workload("C"),
        ]));

        let mut log_ticks = HashMap::new();
        let mut health_ticks = HashMap::new();

        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;

        let removed = removed_ids
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        assert!(
            removed.is_empty(),
            "cleanup removed connectors from another platform: {removed:?}"
        );
    }

    #[tokio::test]
    async fn cleanup_removes_only_orphans_for_current_platform() {
        let all_containers = vec![
            managed_container("A", "opencti"),
            managed_container("B", "opencti"),
            managed_container("C", "opencti"),
            managed_container("D", "opencti"),
            managed_container("X", "openaev"),
        ];

        let removed_ids = Arc::new(Mutex::new(Vec::new()));
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            all_containers,
            Arc::clone(&removed_ids),
        ));
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(FakeApi::new(vec![
            workload("A"),
            workload("B"),
            workload("C"),
        ]));

        let mut log_ticks = HashMap::new();
        let mut health_ticks = HashMap::new();

        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;

        let removed = removed_ids
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        assert_eq!(removed, vec!["D".to_string()]);
    }

    #[tokio::test]
    async fn cleanup_removes_legacy_orphan_without_platform_label() {
        let all_containers = vec![managed_container("A", "opencti"), legacy_container("Z")];

        let removed_ids = Arc::new(Mutex::new(Vec::new()));
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            all_containers,
            Arc::clone(&removed_ids),
        ));
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(FakeApi::new(vec![workload("A")]));

        let mut log_ticks = HashMap::new();
        let mut health_ticks = HashMap::new();

        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;

        let removed = removed_ids
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        assert_eq!(removed, vec!["Z".to_string()]);
    }

    #[tokio::test]
    async fn cleanup_keeps_legacy_container_with_active_workload() {
        let all_containers = vec![managed_container("A", "opencti"), legacy_container("B")];

        let removed_ids = Arc::new(Mutex::new(Vec::new()));
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            all_containers,
            Arc::clone(&removed_ids),
        ));
        let api: Box<dyn ComposerApi + Send + Sync> =
            Box::new(FakeApi::new(vec![workload("A"), workload("B")]));

        let mut log_ticks = HashMap::new();
        let mut health_ticks = HashMap::new();

        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;

        let removed = removed_ids
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        assert!(
            removed.is_empty(),
            "active legacy container should not be removed: {removed:?}"
        );
    }

    #[tokio::test]
    async fn cleanup_removes_stale_named_container_after_workload_rename() {
        // Simulates OpenAEV 2.4.0 scenario: connector ID stays the same but the
        // name changes (e.g. "connector-A" → "connector-a-0f2a85c1").
        // The old deployment should be removed as orphaned.
        let mut stale_container = managed_container("A", "opencti");
        stale_container.name = "connector-a-old-name".to_string();

        let all_containers = vec![stale_container, managed_container("B", "opencti")];

        let removed_ids = Arc::new(Mutex::new(Vec::new()));
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            all_containers,
            Arc::clone(&removed_ids),
        ));
        let api: Box<dyn ComposerApi + Send + Sync> =
            Box::new(FakeApi::new(vec![workload("A"), workload("B")]));

        let mut log_ticks = HashMap::new();
        let mut health_ticks = HashMap::new();

        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;

        let removed = removed_ids
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        assert_eq!(
            removed,
            vec!["A".to_string()],
            "stale-named container should be removed"
        );
    }

    #[tokio::test]
    async fn cleanup_keeps_correctly_named_container() {
        // When the container name matches the expected container_name(), it should be kept.
        let all_containers = vec![
            managed_container("A", "opencti"),
            managed_container("B", "opencti"),
        ];

        let removed_ids = Arc::new(Mutex::new(Vec::new()));
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            all_containers,
            Arc::clone(&removed_ids),
        ));
        let api: Box<dyn ComposerApi + Send + Sync> =
            Box::new(FakeApi::new(vec![workload("A"), workload("B")]));

        let mut log_ticks = HashMap::new();
        let mut health_ticks = HashMap::new();

        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;

        let removed = removed_ids
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        assert!(
            removed.is_empty(),
            "correctly named containers should not be removed: {removed:?}"
        );
    }

    /// Runs one orchestration cycle and returns the (actions, removed ids) seen
    /// by the fake orchestrator.
    async fn run_cycle(
        containers: Vec<OrchestratorContainer>,
        workloads: Vec<ApiWorkload>,
    ) -> (Vec<String>, Vec<String>) {
        let removed_ids = Arc::new(Mutex::new(Vec::new()));
        let orchestrator = FakeOrchestrator::new(containers, Arc::clone(&removed_ids));
        let actions = Arc::clone(&orchestrator.actions);
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(orchestrator);
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(FakeApi::new(workloads));

        let mut log_ticks = HashMap::new();
        let mut health_ticks = HashMap::new();

        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;

        let actions = actions
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        let removed = removed_ids
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        (actions, removed)
    }

    fn starting_workload(id: &str) -> ApiWorkload {
        let mut workload = workload(id);
        workload.requested_status = "starting".to_string();
        workload
    }

    /// Control case for the collision tests below: without a collision, the
    /// workload is reconciled (refreshed on hash change, started/stopped).
    #[tokio::test]
    async fn orchestrate_reconciles_workload_without_collision() {
        let mut outdated = managed_container("A", "opencti");
        set_config_hash(&mut outdated, "old-hash");
        let mut running = managed_container("B", "opencti");
        running.state = "running".to_string();

        let (actions, removed) = run_cycle(
            vec![outdated, running],
            vec![starting_workload("A"), workload("B")],
        )
        .await;

        assert_eq!(actions, vec!["refresh:A", "start:A", "stop:B"]);
        assert!(removed.is_empty(), "nothing should be removed: {removed:?}");
    }

    /// Regression test for #162: a same-named deployment not managed by this
    /// manager (e.g. deployed the "old way") must be left completely untouched.
    #[tokio::test]
    async fn orchestrate_skips_workload_on_name_collision_with_foreign_deployment() {
        let mut foreign = managed_container("OTHER", "opencti");
        foreign.name = workload("A").container_name();
        remove_manager_labels(&mut foreign);

        let (actions, removed) = run_cycle(vec![foreign], vec![starting_workload("A")]).await;

        assert!(
            actions.is_empty(),
            "colliding deployment must not be reconciled: {actions:?}"
        );
        assert!(
            removed.is_empty(),
            "foreign deployment must not be removed: {removed:?}"
        );
    }

    /// Regression test for #162: a same-named deployment left by a deleted
    /// workload of this manager is not reconciled for the new workload, but
    /// cleaned up as an orphan so the new workload deploys on the next cycle.
    #[tokio::test]
    async fn orchestrate_skips_workload_on_name_collision_and_cleans_orphan() {
        let mut orphan = managed_container("OTHER", "opencti");
        orphan.name = workload("A").container_name();

        let (actions, removed) = run_cycle(vec![orphan], vec![starting_workload("A")]).await;

        assert!(
            actions.is_empty(),
            "colliding deployment must not be reconciled: {actions:?}"
        );
        assert_eq!(removed, vec!["OTHER".to_string()]);
    }

    /// Regression test: a same-named deployment without any composer label (e.g.
    /// deployed by hand) used to be reconciled, panicking on the missing config
    /// hash. It must be skipped and left untouched.
    #[tokio::test]
    async fn orchestrate_skips_workload_on_name_collision_with_unlabeled_deployment() {
        let mut unlabeled = managed_container("OTHER", "opencti");
        unlabeled.name = workload("A").container_name();
        unlabeled.labels.clear();
        unlabeled.envs.clear();

        let (actions, removed) = run_cycle(vec![unlabeled], vec![starting_workload("A")]).await;

        assert!(
            actions.is_empty(),
            "unlabeled deployment must not be reconciled: {actions:?}"
        );
        assert!(
            removed.is_empty(),
            "unlabeled deployment must not be removed: {removed:?}"
        );
    }

    /// Runs `cycles` orchestration cycles sharing the same log schedule state,
    /// starting with the given workloads' logs already due, and returns the
    /// logs pushed to the platform.
    async fn run_cycles_with_due_logs(
        containers: Vec<OrchestratorContainer>,
        workloads: Vec<ApiWorkload>,
        cycles: usize,
    ) -> Vec<(String, Vec<String>)> {
        let api = FakeApi::new(workloads.clone());
        let pushed_logs = Arc::clone(&api.pushed_logs);
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            containers,
            Arc::new(Mutex::new(Vec::new())),
        ));
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(api);

        // FakeApi's logs schedule is 1h: pretend the last push was 2h ago.
        let overdue = Instant::now()
            .checked_sub(Duration::from_secs(7200))
            .unwrap();
        let mut log_ticks: HashMap<String, Instant> =
            workloads.iter().map(|c| (c.id.clone(), overdue)).collect();
        let mut health_ticks = HashMap::new();
        for _ in 0..cycles {
            orchestrate_with_image_interval(
                &mut log_ticks,
                &mut health_ticks,
                &mut HashMap::new(),
                Duration::ZERO,
                &orchestrator,
                &api,
            )
            .await;
        }

        let pushed = pushed_logs
            .lock()
            .expect("mutex should not be poisoned")
            .clone();
        pushed
    }

    /// Regression test: logs used to share a single timer, so only the first
    /// workload of each cycle ever had its logs pushed to the platform.
    #[tokio::test]
    async fn logs_are_pushed_for_every_due_workload_once_per_schedule() {
        let pushed = run_cycles_with_due_logs(
            vec![
                managed_container("A", "opencti"),
                managed_container("B", "opencti"),
                managed_container("C", "opencti"),
            ],
            vec![workload("A"), workload("B"), workload("C")],
            2,
        )
        .await;

        let ids: Vec<&str> = pushed.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["A", "B", "C"],
            "each connector once, not again on the 2nd cycle"
        );
    }

    fn running_workload(id: &str) -> ApiWorkload {
        let mut workload = starting_workload(id);
        workload.current_status = Some("started".to_string());
        workload
    }

    fn running_container(id: &str, started_at: &str) -> OrchestratorContainer {
        let mut container = managed_container(id, "opencti");
        container.state = "running".to_string();
        container.started_at = Some(started_at.to_string());
        container
    }

    /// Runs one cycle over the given containers with the given health schedule
    /// state, and returns the health reports sent to the platform.
    async fn run_health_cycle(
        health_ticks: &mut HashMap<String, HealthTick>,
        containers: Vec<OrchestratorContainer>,
        workloads: Vec<ApiWorkload>,
    ) -> Vec<(String, String)> {
        let api = FakeApi::new(workloads);
        let patched_health = Arc::clone(&api.patched_health);
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(api);
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            containers,
            Arc::new(Mutex::new(Vec::new())),
        ));
        let mut log_ticks = HashMap::new();
        orchestrate_with_image_interval(
            &mut log_ticks,
            health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;
        patched_health
            .lock()
            .expect("mutex should not be poisoned")
            .clone()
    }

    /// Moves every health schedule one full period back, as if 30 s had elapsed.
    fn elapse_health_schedule(health_ticks: &mut HashMap<String, HealthTick>) {
        for tick in health_ticks.values_mut() {
            tick.at = tick.at.checked_sub(HEALTH_SCHEDULE).unwrap();
        }
    }

    /// #238: a container that restarted after an OOM kill reports how it ended in
    /// its health and in a log line, so the failure survives the restart.
    #[tokio::test]
    async fn the_last_termination_is_reported_in_health_and_logs() {
        let termination = crate::orchestrator::ContainerTermination {
            reason: Some("OOMKilled".to_string()),
            exit_code: Some(137),
            finished_at: Some("2026-11-23T04:59:58Z".to_string()),
        };
        let mut container = running_container("A", "2026-11-23T05:00:00Z");
        container.restart_count = 1;
        container.last_termination = Some(termination.clone());
        let api = FakeApi::new(vec![running_workload("A")]);
        let patched_terminations = Arc::clone(&api.patched_terminations);
        let pushed_logs = Arc::clone(&api.pushed_logs);
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(api);
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(FakeOrchestrator::new(
            vec![container],
            Arc::new(Mutex::new(Vec::new())),
        ));
        let mut log_ticks: HashMap<String, Instant> = HashMap::from([(
            "A".to_string(),
            Instant::now()
                .checked_sub(Duration::from_secs(7200))
                .unwrap(),
        )]);
        let mut health_ticks = HashMap::new();
        let mut image_ticks = HashMap::new();

        orchestrate(
            &mut log_ticks,
            &mut health_ticks,
            &mut image_ticks,
            &orchestrator,
            &api,
        )
        .await;

        let terminations = patched_terminations.lock().unwrap().clone();
        assert_eq!(terminations, vec![Some(termination.clone())]);
        let logs = pushed_logs.lock().unwrap().clone();
        assert_eq!(logs.len(), 1);
        assert!(logs[0].1.contains(&termination.log_line()), "{logs:?}");
    }

    /// Regression test: health used to share a single timer, so only the first
    /// running workload of each cycle ever reported its health to the platform.
    #[tokio::test]
    async fn health_is_reported_for_every_running_workload_once_per_schedule() {
        let containers = || {
            vec![
                running_container("A", "2026-11-23T05:00:00Z"),
                running_container("B", "2026-11-23T05:00:00Z"),
                running_container("C", "2026-11-23T05:00:00Z"),
            ]
        };
        let workloads = || {
            vec![
                running_workload("A"),
                running_workload("B"),
                running_workload("C"),
            ]
        };
        let mut health_ticks = HashMap::new();
        let ids = |reports: Vec<(String, String)>| -> Vec<String> {
            reports.into_iter().map(|(id, _)| id).collect()
        };

        // First cycle: never reported, every workload reports at once
        let first = run_health_cycle(&mut health_ticks, containers(), workloads()).await;
        assert_eq!(ids(first), vec!["A", "B", "C"]);
        // Same schedule period: nothing is due
        let same_period = run_health_cycle(&mut health_ticks, containers(), workloads()).await;
        assert!(same_period.is_empty(), "not due yet: {same_period:?}");
        // 30 s later: every workload reports again, not only the first one
        elapse_health_schedule(&mut health_ticks);
        let next_period = run_health_cycle(&mut health_ticks, containers(), workloads()).await;
        assert_eq!(ids(next_period), vec!["A", "B", "C"]);
    }

    /// Regression test: a container recreated by a refresh, or restarted in place,
    /// is already running at the next cycle; its new start time used to wait for
    /// a Stopped -> Started transition that the composer never saw.
    #[tokio::test]
    async fn health_is_reported_at_once_when_the_container_changed() {
        let mut health_ticks = HashMap::new();
        let first = run_health_cycle(
            &mut health_ticks,
            vec![
                running_container("A", "2026-11-23T04:57:00Z"),
                running_container("B", "2026-11-23T04:57:00Z"),
            ],
            vec![running_workload("A"), running_workload("B")],
        )
        .await;
        assert_eq!(first.len(), 2);

        // In-place restart of A (new start time), recreate of B (new container id),
        // both within the same schedule period
        let mut recreated = running_container("B", "2026-11-23T04:57:00Z");
        recreated.id = "container-B-recreated".to_string();
        let changed = run_health_cycle(
            &mut health_ticks,
            vec![running_container("A", "2026-11-23T05:53:00Z"), recreated],
            vec![running_workload("A"), running_workload("B")],
        )
        .await;
        assert_eq!(
            changed,
            vec![
                ("A".to_string(), "2026-11-23T05:53:00Z".to_string()),
                ("B".to_string(), "2026-11-23T04:57:00Z".to_string()),
            ]
        );
    }

    /// The health schedule of a deleted workload is dropped with it.
    #[tokio::test]
    async fn health_schedule_of_a_deleted_workload_is_dropped() {
        let mut health_ticks = HashMap::new();
        run_health_cycle(
            &mut health_ticks,
            vec![running_container("A", "2026-11-23T05:00:00Z")],
            vec![running_workload("A")],
        )
        .await;
        assert!(health_ticks.contains_key("A"));
        run_health_cycle(&mut health_ticks, vec![], vec![]).await;
        assert!(health_ticks.is_empty());
    }

    /// A skipped colliding workload reports why to the platform (on the logs
    /// schedule), not only in the manager logs.
    #[tokio::test]
    async fn collision_is_reported_to_the_platform_once_per_schedule() {
        let mut foreign = managed_container("OTHER", "opencti");
        foreign.name = workload("A").container_name();
        remove_manager_labels(&mut foreign);

        let pushed = run_cycles_with_due_logs(vec![foreign], vec![workload("A")], 2).await;

        assert_eq!(
            pushed.len(),
            1,
            "one message per schedule, not every cycle: {pushed:?}"
        );
        let (id, logs) = &pushed[0];
        assert_eq!(id, "A");
        assert!(
            logs[0].contains("Connector not deployed") && logs[0].contains("OTHER"),
            "unexpected message: {logs:?}"
        );
    }

    fn undecryptable_workload(id: &str) -> ApiWorkload {
        let mut workload = workload(id);
        workload.undecryptable_keys = vec!["OPENCTI_TOKEN".to_string()];
        workload
    }

    fn outdated_container(id: &str) -> OrchestratorContainer {
        let mut container = managed_container(id, "opencti");
        set_config_hash(&mut container, "old-hash");
        container
    }

    /// Control case: a decryptable configuration change is applied.
    #[tokio::test]
    async fn orchestrate_refreshes_and_deploys_decryptable_workloads() {
        let (actions, removed) = run_cycle(
            vec![outdated_container("A")],
            vec![workload("A"), workload("B")],
        )
        .await;

        assert_eq!(actions, vec!["refresh:A", "deploy:B"]);
        assert!(removed.is_empty(), "nothing should be removed: {removed:?}");
    }

    /// Regression test for #164: a configuration change that cannot be fully
    /// decrypted must not refresh (overwrite) the running deployment, and the
    /// deployment must not be removed as an orphan either.
    #[tokio::test]
    async fn orchestrate_keeps_existing_deployment_when_secrets_cannot_be_decrypted() {
        let (actions, removed) = run_cycle(
            vec![outdated_container("A")],
            vec![undecryptable_workload("A")],
        )
        .await;

        assert!(
            actions.is_empty(),
            "deployment must be left untouched: {actions:?}"
        );
        assert!(
            removed.is_empty(),
            "deployment must not be removed: {removed:?}"
        );
    }

    /// Regression test for #164: a workload whose secrets cannot be decrypted
    /// is not deployed with blank values.
    #[tokio::test]
    async fn orchestrate_does_not_deploy_when_secrets_cannot_be_decrypted() {
        let (actions, _) = run_cycle(vec![], vec![undecryptable_workload("A")]).await;

        assert!(
            actions.is_empty(),
            "connector must not be deployed: {actions:?}"
        );
    }

    /// Start/stop reuse the existing deployment and its previous configuration,
    /// so they keep being honored while secrets cannot be decrypted.
    #[tokio::test]
    async fn orchestrate_still_stops_workload_when_secrets_cannot_be_decrypted() {
        let mut running = outdated_container("A");
        running.state = "running".to_string();

        let (actions, removed) = run_cycle(vec![running], vec![undecryptable_workload("A")]).await;

        assert_eq!(actions, vec!["stop:A"]);
        assert!(
            removed.is_empty(),
            "deployment must not be removed: {removed:?}"
        );
    }

    /// Regression test for #136: the platform filter must read the current
    /// platform label, otherwise the other platform's workloads look like
    /// orphans and get deleted.
    #[tokio::test]
    async fn cleanup_does_not_delete_other_platform_workloads_with_current_labels() {
        let (_, removed) = run_cycle(
            vec![
                current_container("A", "opencti"),
                current_container("X", "openaev"),
                current_container("Y", "openaev"),
            ],
            vec![workload("A")],
        )
        .await;

        assert!(
            removed.is_empty(),
            "cleanup removed workloads from another platform: {removed:?}"
        );
    }

    #[tokio::test]
    async fn cleanup_removes_orphans_with_current_labels() {
        let (_, removed) = run_cycle(
            vec![
                current_container("A", "opencti"),
                current_container("D", "opencti"),
                current_container("X", "openaev"),
            ],
            vec![workload("A")],
        )
        .await;

        assert_eq!(removed, vec!["D".to_string()]);
    }

    #[tokio::test]
    async fn orchestrate_refreshes_outdated_container_with_current_hash_key() {
        let mut outdated = current_container("A", "opencti");
        outdated
            .envs
            .insert(ENV_CONFIG_HASH.to_string(), "old-hash".to_string());
        let up_to_date = current_container("B", "opencti");

        let (actions, removed) = run_cycle(
            vec![outdated, up_to_date],
            vec![workload("A"), workload("B")],
        )
        .await;

        assert_eq!(actions, vec!["refresh:A"]);
        assert!(removed.is_empty(), "nothing should be removed: {removed:?}");
    }

    /// Runs one cycle over workload A whose configuration changed, its tag
    /// resolving as given, and returns the actions of the fake orchestrator.
    async fn run_configuration_change(resolved: Result<Option<String>, String>) -> Vec<String> {
        let mut outdated = current_container("A", "opencti");
        outdated
            .envs
            .insert(ENV_CONFIG_HASH.to_string(), "old-hash".to_string());
        let mut orchestrator =
            FakeOrchestrator::new(vec![outdated], Arc::new(Mutex::new(Vec::new())));
        orchestrator
            .resolved_digests
            .insert("A".to_string(), resolved);
        let actions = Arc::clone(&orchestrator.actions);
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(orchestrator);
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(FakeApi::new(vec![workload("A")]));
        orchestrate_with_image_interval(
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;
        actions
            .lock()
            .expect("mutex should not be poisoned")
            .clone()
    }

    /// A configuration change on a moving tag is deployed on the digest the tag
    /// points to now, never on the bare tag: a node that cached an older image
    /// under `:rolling` would start the old image with the new configuration
    /// (a connector-sdk fix pushed under `:rolling` stayed absent on restart).
    #[tokio::test]
    async fn a_configuration_change_on_a_moving_tag_pins_the_current_digest() {
        let actions = run_configuration_change(Ok(Some(NEW_DIGEST.to_string()))).await;

        assert_eq!(actions, vec![format!("refresh_image@{NEW_DIGEST}:A")]);
    }

    /// A pinned version does not move: the refresh keeps the image as written.
    #[tokio::test]
    async fn a_configuration_change_on_a_pinned_image_refreshes_on_it() {
        let actions = run_configuration_change(Ok(None)).await;

        assert_eq!(actions, vec!["refresh:A"]);
    }

    /// A registry error never blocks a configuration change: refreshed on the tag.
    #[tokio::test]
    async fn a_configuration_change_is_applied_when_the_registry_cannot_be_read() {
        let actions = run_configuration_change(Err("the registry answered 503".to_string())).await;

        assert_eq!(actions, vec!["refresh:A"]);
    }

    /// A container deployed before #136 is only refreshed when its legacy
    /// hash differs: upgrading the composer alone does not redeploy it.
    #[tokio::test]
    async fn orchestrate_compares_legacy_hash_of_containers_deployed_before_136() {
        let mut outdated = legacy_container("A");
        outdated
            .envs
            .insert("OPENCTI_CONFIG_HASH".to_string(), "old-hash".to_string());
        let up_to_date = legacy_container("B");

        let (actions, removed) = run_cycle(
            vec![outdated, up_to_date],
            vec![workload("A"), workload("B")],
        )
        .await;

        assert_eq!(actions, vec!["refresh:A"]);
        assert!(removed.is_empty(), "nothing should be removed: {removed:?}");
    }

    /// After a rollback, a composer refreshing a workload with an older version
    /// only updates its legacy hash: the stale current one must not hide a
    /// configuration change once the composer is upgraded again.
    #[tokio::test]
    async fn orchestrate_compares_the_legacy_hash_updated_by_an_older_composer() {
        let mut refreshed_by_older = managed_container("A", "opencti");
        refreshed_by_older.envs.insert(
            "OPENCTI_CONFIG_HASH".to_string(),
            "older-composer-hash".to_string(),
        );

        let (actions, removed) = run_cycle(vec![refreshed_by_older], vec![workload("A")]).await;

        assert_eq!(actions, vec!["refresh:A"]);
        assert!(removed.is_empty(), "nothing should be removed: {removed:?}");
    }

    #[tokio::test]
    async fn orchestrate_detects_name_collision_with_current_labels() {
        let mut orphan = current_container("OTHER", "opencti");
        orphan.name = workload("A").container_name();

        let (actions, removed) = run_cycle(vec![orphan], vec![starting_workload("A")]).await;

        assert!(
            actions.is_empty(),
            "colliding deployment must not be reconciled: {actions:?}"
        );
        assert_eq!(removed, vec!["OTHER".to_string()]);
    }

    const RUNNING_DIGEST: &str =
        "sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const NEW_DIGEST: &str =
        "sha256:2222222222222222222222222222222222222222222222222222222222222222";

    /// What one cycle did about the image of a running workload on its tag.
    struct ImageCycle {
        actions: Vec<String>,
        lookups: Vec<String>,
        logs: Vec<(String, Vec<String>)>,
    }

    /// Runs one cycle over a running workload A (configuration unchanged) whose
    /// container runs RUNNING_DIGEST and whose tag resolves as given, the logs due.
    async fn run_image_cycle(
        image_ticks: &mut HashMap<String, Instant>,
        interval: Duration,
        image: &str,
        resolved: Result<Option<String>, String>,
        unpullable: bool,
    ) -> ImageCycle {
        let mut container = running_container("A", "2026-11-27T02:00:00Z");
        container.image_digest = Some(RUNNING_DIGEST.to_string());
        let mut workload = running_workload("A");
        workload.image = image.to_string();
        let mut orchestrator =
            FakeOrchestrator::new(vec![container], Arc::new(Mutex::new(Vec::new())));
        orchestrator
            .resolved_digests
            .insert("A".to_string(), resolved);
        if unpullable {
            orchestrator.unpullable = vec!["A".to_string()];
        }
        let actions = Arc::clone(&orchestrator.actions);
        let lookups = Arc::clone(&orchestrator.lookups);
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(orchestrator);
        let api = FakeApi::new(vec![workload]);
        let pushed_logs = Arc::clone(&api.pushed_logs);
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(api);
        let overdue = Instant::now()
            .checked_sub(Duration::from_secs(7200))
            .unwrap();
        let mut log_ticks = HashMap::from([("A".to_string(), overdue)]);
        let mut health_ticks = HashMap::new();
        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            image_ticks,
            interval,
            &orchestrator,
            &api,
        )
        .await;
        let lock = |mutex: &Arc<Mutex<Vec<String>>>| {
            mutex.lock().expect("mutex should not be poisoned").clone()
        };
        ImageCycle {
            actions: lock(&actions),
            lookups: lock(&lookups),
            logs: pushed_logs
                .lock()
                .expect("mutex should not be poisoned")
                .clone(),
        }
    }

    const TEN_MINUTES: Duration = Duration::from_secs(600);

    /// #237: a new image pushed under a moving tag redeploys the workload on it.
    #[tokio::test]
    async fn a_workload_is_redeployed_when_its_moving_tag_points_to_a_new_image() {
        let outcome = run_image_cycle(
            &mut HashMap::new(),
            TEN_MINUTES,
            "ghcr.io/acme/test:rolling",
            Ok(Some(NEW_DIGEST.to_string())),
            false,
        )
        .await;

        assert_eq!(
            outcome.actions,
            vec![format!("refresh_image@{NEW_DIGEST}:A")]
        );
        let (_, logs) = &outcome.logs[0];
        assert_eq!(
            logs.last(),
            Some(&format!(
                "[XTM Composer] Image updated: {RUNNING_DIGEST} -> {NEW_DIGEST}"
            ))
        );
    }

    /// #237: the tag still points to the running image, nothing is touched.
    #[tokio::test]
    async fn a_workload_whose_tag_points_to_the_running_image_is_untouched() {
        let outcome = run_image_cycle(
            &mut HashMap::new(),
            TEN_MINUTES,
            "ghcr.io/acme/test:rolling",
            Ok(Some(RUNNING_DIGEST.to_string())),
            false,
        )
        .await;

        assert!(outcome.actions.is_empty(), "{:?}", outcome.actions);
        assert_eq!(outcome.lookups, vec!["A"]);
    }

    /// #237: a pinned version or digest does not move (the engine answers None).
    #[tokio::test]
    async fn a_workload_on_a_pinned_image_is_untouched() {
        let outcome = run_image_cycle(
            &mut HashMap::new(),
            TEN_MINUTES,
            "ghcr.io/acme/test:6.9.0",
            Ok(None),
            false,
        )
        .await;

        assert!(outcome.actions.is_empty(), "{:?}", outcome.actions);
    }

    /// #237: a registry error keeps the running workload, logged by the composer only.
    #[tokio::test]
    async fn a_registry_error_keeps_the_running_workload() {
        let outcome = run_image_cycle(
            &mut HashMap::new(),
            TEN_MINUTES,
            "ghcr.io/acme/test:rolling",
            Err("the registry answered 503".to_string()),
            false,
        )
        .await;

        assert!(outcome.actions.is_empty(), "{:?}", outcome.actions);
        let (_, logs) = &outcome.logs[0];
        assert_eq!(logs, &vec!["connector log line".to_string()]);
    }

    /// #237: a new image that cannot be pulled keeps the running deployment.
    #[tokio::test]
    async fn a_new_image_that_cannot_be_pulled_keeps_the_running_workload() {
        let outcome = run_image_cycle(
            &mut HashMap::new(),
            TEN_MINUTES,
            "ghcr.io/acme/test:rolling",
            Ok(Some(NEW_DIGEST.to_string())),
            true,
        )
        .await;

        assert!(outcome.actions.is_empty(), "{:?}", outcome.actions);
        let (_, logs) = &outcome.logs[0];
        assert!(
            logs.last().unwrap().starts_with(
                "[XTM Composer] Connector not updated, the previous deployment is kept"
            ),
            "{logs:?}"
        );
    }

    /// #237: at most one registry lookup per workload per interval; 0 disables them.
    #[tokio::test]
    async fn the_registry_is_looked_up_once_per_interval() {
        let mut image_ticks = HashMap::new();
        let resolved = || Ok(Some(RUNNING_DIGEST.to_string()));
        let first = run_image_cycle(
            &mut image_ticks,
            TEN_MINUTES,
            "acme/test:rolling",
            resolved(),
            false,
        )
        .await;
        let second = run_image_cycle(
            &mut image_ticks,
            TEN_MINUTES,
            "acme/test:rolling",
            resolved(),
            false,
        )
        .await;
        for tick in image_ticks.values_mut() {
            *tick = tick.checked_sub(TEN_MINUTES).unwrap();
        }
        let third = run_image_cycle(
            &mut image_ticks,
            TEN_MINUTES,
            "acme/test:rolling",
            resolved(),
            false,
        )
        .await;
        let disabled = run_image_cycle(
            &mut HashMap::new(),
            Duration::ZERO,
            "acme/test:rolling",
            resolved(),
            false,
        )
        .await;

        assert_eq!(first.lookups, vec!["A"]);
        assert!(second.lookups.is_empty(), "{:?}", second.lookups);
        assert_eq!(third.lookups, vec!["A"]);
        assert!(disabled.lookups.is_empty(), "{:?}", disabled.lookups);
    }

    /// What one orchestration cycle did, the workloads' logs being due.
    struct CycleOutcome {
        actions: Vec<String>,
        removed: Vec<String>,
        statuses: Vec<(String, WorkloadStatus)>,
        logs: Vec<(String, Vec<String>)>,
    }

    async fn run_cycle_with_unpullable_images(
        containers: Vec<OrchestratorContainer>,
        workloads: Vec<ApiWorkload>,
        unpullable: &[&str],
    ) -> CycleOutcome {
        let removed_ids = Arc::new(Mutex::new(Vec::new()));
        let mut orchestrator = FakeOrchestrator::new(containers, Arc::clone(&removed_ids));
        orchestrator.unpullable = unpullable.iter().map(|id| id.to_string()).collect();
        let actions = Arc::clone(&orchestrator.actions);
        let orchestrator: Box<dyn Orchestrator + Send + Sync> = Box::new(orchestrator);
        let api = FakeApi::new(workloads.clone());
        let pushed_logs = Arc::clone(&api.pushed_logs);
        let patched_statuses = Arc::clone(&api.patched_statuses);
        let api: Box<dyn ComposerApi + Send + Sync> = Box::new(api);

        // FakeApi's logs schedule is 1h: pretend the last push was 2h ago.
        let overdue = Instant::now()
            .checked_sub(Duration::from_secs(7200))
            .unwrap();
        let mut log_ticks: HashMap<String, Instant> =
            workloads.iter().map(|c| (c.id.clone(), overdue)).collect();
        let mut health_ticks = HashMap::new();
        orchestrate_with_image_interval(
            &mut log_ticks,
            &mut health_ticks,
            &mut HashMap::new(),
            Duration::ZERO,
            &orchestrator,
            &api,
        )
        .await;

        let lock = |mutex: &Arc<Mutex<Vec<String>>>| {
            mutex.lock().expect("mutex should not be poisoned").clone()
        };
        CycleOutcome {
            actions: lock(&actions),
            removed: lock(&removed_ids),
            statuses: patched_statuses
                .lock()
                .expect("mutex should not be poisoned")
                .clone(),
            logs: pushed_logs
                .lock()
                .expect("mutex should not be poisoned")
                .clone(),
        }
    }

    /// Regression test for #206: the running deployment used to be removed before
    /// the pull of the new image, which left the workload without any deployment.
    #[tokio::test]
    async fn orchestrate_keeps_the_running_deployment_when_the_new_image_cannot_be_pulled() {
        let mut running = outdated_container("A");
        running.state = "running".to_string();
        let mut workload = starting_workload("A");
        workload.current_status = Some("started".to_string());

        let outcome = run_cycle_with_unpullable_images(vec![running], vec![workload], &["A"]).await;

        assert!(
            outcome.actions.is_empty(),
            "deployment must not be refreshed: {:?}",
            outcome.actions
        );
        assert!(
            outcome.removed.is_empty(),
            "deployment must not be removed: {:?}",
            outcome.removed
        );
        assert!(
            outcome.statuses.is_empty(),
            "status must stay started: {:?}",
            outcome.statuses
        );
        let (id, logs) = &outcome.logs[0];
        assert_eq!(id, "A");
        assert_eq!(
            logs.last().map(String::as_str),
            Some(
                "[XTM Composer] Connector not updated, the previous deployment is kept: the image \"ghcr.io/acme/test:latest\" cannot be pulled: manifest unknown"
            ),
            "workload logs then the composer message: {logs:?}"
        );
    }

    /// Regression test for #206: a workload whose image cannot be pulled is not
    /// deployed, the platform is told why and no longer shows it started.
    #[tokio::test]
    async fn orchestrate_reports_a_workload_whose_image_cannot_be_pulled() {
        let mut workload = starting_workload("A");
        workload.current_status = Some("started".to_string());

        let outcome = run_cycle_with_unpullable_images(vec![], vec![workload], &["A"]).await;

        assert!(
            outcome.actions.is_empty(),
            "workload must not be deployed: {:?}",
            outcome.actions
        );
        assert_eq!(
            outcome.statuses,
            vec![("A".to_string(), WorkloadStatus::Stopped)]
        );
        assert_eq!(
            outcome.logs,
            vec![(
                "A".to_string(),
                vec!["[XTM Composer] Connector not deployed: the image \"ghcr.io/acme/test:latest\" cannot be pulled: manifest unknown".to_string()]
            )]
        );
    }

    /// Regression test for #206: a deployment whose orchestrator cannot pull the
    /// image (Kubernetes ErrImagePull) is reported, and not started again.
    #[tokio::test]
    async fn orchestrate_reports_a_deployment_waiting_for_its_image() {
        let mut waiting = managed_container("A", "opencti");
        waiting.image_pull_error = Some(ImagePullError {
            image: "ghcr.io/acme/test:latest".to_string(),
            error: "ImagePullBackOff".to_string(),
        });

        let outcome =
            run_cycle_with_unpullable_images(vec![waiting], vec![starting_workload("A")], &[])
                .await;

        assert!(
            outcome.actions.is_empty(),
            "deployment must not be started: {:?}",
            outcome.actions
        );
        let (_, logs) = &outcome.logs[0];
        assert_eq!(
            logs.last().map(String::as_str),
            Some(
                "[XTM Composer] Connector waiting for its image: the image \"ghcr.io/acme/test:latest\" cannot be pulled: ImagePullBackOff"
            )
        );
    }

    /// During a Kubernetes rolling update to a missing image, the previous pod keeps
    /// running: the message says the deployment was not updated.
    #[tokio::test]
    async fn orchestrate_reports_a_rolling_update_waiting_for_its_image() {
        let mut updating = managed_container("A", "opencti");
        updating.state = "running".to_string();
        updating.image_pull_error = Some(ImagePullError {
            image: "ghcr.io/acme/test:latest".to_string(),
            error: "ImagePullBackOff".to_string(),
        });

        let outcome =
            run_cycle_with_unpullable_images(vec![updating], vec![starting_workload("A")], &[])
                .await;

        assert!(
            outcome.actions.is_empty(),
            "deployment must be left running: {:?}",
            outcome.actions
        );
        let (_, logs) = &outcome.logs[0];
        assert_eq!(
            logs.last().map(String::as_str),
            Some(
                "[XTM Composer] Connector not updated, the previous deployment is kept: the image \"ghcr.io/acme/test:latest\" cannot be pulled: ImagePullBackOff"
            )
        );
    }

    /// A deployment waiting for its image reports stopped, but a stop request still
    /// scales it down: otherwise it would start once the image is available.
    #[tokio::test]
    async fn orchestrate_stops_a_deployment_waiting_for_its_image() {
        let mut waiting = managed_container("A", "opencti");
        waiting.image_pull_error = Some(ImagePullError {
            image: "ghcr.io/acme/test:latest".to_string(),
            error: "ImagePullBackOff".to_string(),
        });

        let outcome =
            run_cycle_with_unpullable_images(vec![waiting], vec![workload("A")], &[]).await;

        assert_eq!(outcome.actions, vec!["stop:A"]);
    }

    #[test]
    fn detect_mismatch_returns_found_id_on_collision() {
        let container = managed_container("A", "opencti");
        // Same container (name-based lookup) but reconciled for a different id.
        assert_eq!(
            detect_workload_id_mismatch(&container, "B"),
            Some("A".to_string())
        );
        // No false positive when the ids match.
        assert_eq!(detect_workload_id_mismatch(&container, "A"), None);
        // A container without the label was not deployed by the composer.
        let mut unlabeled = managed_container("A", "opencti");
        unlabeled.labels.clear();
        assert_eq!(
            detect_workload_id_mismatch(&unlabeled, "A"),
            Some("<unlabeled>".to_string())
        );
    }
}
