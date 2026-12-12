//! Deployment policy shared by the API, CLI and provider protocol.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentPolicy {
    #[serde(default = "default_strategy")]
    pub strategy: String,
    /// Do not mount a persistent home. Existing disks remain retained.
    #[serde(default)]
    pub stateless: bool,
    #[serde(default = "default_deadline")]
    pub deadline_seconds: u32,
    #[serde(default = "default_rollback")]
    pub auto_rollback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheck>,
    /// Restart a running container after consecutive failed checks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liveness_check: Option<LivenessCheck>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LivenessCheck {
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default = "default_liveness_period")]
    pub period_seconds: u16,
    #[serde(default = "default_liveness_timeout")]
    pub timeout_seconds: u16,
    #[serde(default = "default_liveness_failures")]
    pub failure_threshold: u8,
}

fn default_liveness_period() -> u16 {
    10
}

fn default_liveness_timeout() -> u16 {
    1
}

fn default_liveness_failures() -> u8 {
    3
}

fn valid_probe_endpoint(port: u16, path: Option<&str>) -> bool {
    port > 0
        && path.is_none_or(|path| {
            path.starts_with('/') && path.len() <= 1024 && !path.chars().any(char::is_control)
        })
}

impl LivenessCheck {
    fn validate(&self) -> Result<(), &'static str> {
        if !valid_probe_endpoint(self.port, self.path.as_deref()) {
            return Err("liveness check requires a nonzero port and an absolute HTTP path");
        }
        if !(1..=3600).contains(&self.period_seconds) {
            return Err("liveness check period_seconds must be between 1 and 3600");
        }
        if !(1..=self.period_seconds).contains(&self.timeout_seconds) {
            return Err("liveness check timeout_seconds must be between 1 and period_seconds");
        }
        if self.failure_threshold == 0 {
            return Err("liveness check failure_threshold must be between 1 and 255");
        }
        Ok(())
    }
}

fn default_strategy() -> String {
    "auto".into()
}
fn default_deadline() -> u32 {
    600
}
fn default_rollback() -> bool {
    true
}

impl Default for DeploymentPolicy {
    fn default() -> Self {
        Self {
            strategy: default_strategy(),
            stateless: false,
            deadline_seconds: default_deadline(),
            auto_rollback: true,
            health_check: None,
            liveness_check: None,
        }
    }
}

impl DeploymentPolicy {
    pub fn validate(&self) -> Result<(), &'static str> {
        if !matches!(self.strategy.as_str(), "auto" | "rolling" | "recreate") {
            return Err("deployment strategy must be auto, rolling, or recreate");
        }
        if self.strategy == "rolling" && !self.stateless {
            return Err(
                "rolling deployments require stateless=true; persistent homes are retained without being mounted",
            );
        }
        if !(60..=3600).contains(&self.deadline_seconds) {
            return Err("deployment deadline must be between 60 and 3600 seconds");
        }
        if let Some(check) = &self.health_check
            && !valid_probe_endpoint(check.port, check.path.as_deref())
        {
            return Err("health check requires a nonzero port and an absolute HTTP path");
        }
        if let Some(check) = &self.liveness_check {
            check.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::DeploymentPolicy;

    #[test]
    fn liveness_is_optional_and_checks_its_own_endpoint_and_timing()
    -> Result<(), Box<dyn std::error::Error>> {
        let existing: DeploymentPolicy = serde_json::from_value(json!({
            "health_check": {"port": 8080, "path": "/ready"}
        }))?;
        existing.validate()?;
        assert!(
            serde_json::to_value(existing)?
                .get("liveness_check")
                .is_none()
        );

        let configured: DeploymentPolicy = serde_json::from_value(json!({
            "liveness_check": {"port": 9090, "path": "/live"}
        }))?;
        configured.validate()?;
        let serialized = serde_json::to_value(configured)?;
        let check = &serialized["liveness_check"];
        assert_eq!(check["period_seconds"], 10);
        assert_eq!(check["timeout_seconds"], 1);
        assert_eq!(check["failure_threshold"], 3);

        for (field, value) in [
            ("port", json!(0)),
            ("path", json!("https://example.invalid/live")),
            ("path", json!("/live\n")),
            ("period_seconds", json!(3601)),
            ("timeout_seconds", json!(11)),
            ("failure_threshold", json!(0)),
        ] {
            let mut invalid = serialized.clone();
            invalid["liveness_check"][field] = value;
            let policy: DeploymentPolicy = serde_json::from_value(invalid)?;
            assert!(policy.validate().is_err(), "invalid {field} was accepted");
        }
        Ok(())
    }
}
