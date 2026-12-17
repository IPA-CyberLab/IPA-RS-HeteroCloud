mod deployment;
pub use deployment::{DeploymentPolicy, HealthCheck, LivenessCheck};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use chrono::{DateTime, Utc};
use ipnet::IpNet;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

pub mod vpc;
pub use vpc::{FlashVpcAttachment, VpcNat, VpcPeer, VpcRule, VpcSpec};

pub const POLICY_VERSION: &str = "2026-07-31";
pub const SYOUYU_REGION: &str = "heteronet-global";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct UserId(pub Uuid);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct OrganizationId(pub Uuid);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ProjectId(pub Uuid);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct PrincipalId(pub Uuid);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct PolicyId(pub Uuid);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ServiceInstanceId(pub Uuid);

macro_rules! impl_id {
    ($name:ident) => {
        impl $name {
            #[must_use]
            pub fn new() -> Self {
                Self(Uuid::now_v7())
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::new()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }
    };
}

impl_id!(UserId);
impl_id!(OrganizationId);
impl_id!(ProjectId);
impl_id!(PrincipalId);
impl_id!(PolicyId);
impl_id!(ServiceInstanceId);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UserStatus {
    Active,
    Suspended,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct User {
    pub id: UserId,
    pub email: String,
    pub display_name: String,
    pub status: UserStatus,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Organization {
    pub id: OrganizationId,
    pub slug: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Project {
    pub id: ProjectId,
    pub organization_id: OrganizationId,
    pub slug: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalKind {
    User,
    ServiceAccount,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Principal {
    pub id: PrincipalId,
    pub organization_id: OrganizationId,
    pub kind: PrincipalKind,
    pub name: String,
    pub user_id: Option<UserId>,
    pub enabled: bool,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "PascalCase")]
pub enum PolicyEffect {
    Allow,
    Deny,
}

pub type PolicyConditions = BTreeMap<String, BTreeMap<String, Vec<String>>>;
type AwsPolicyConditions = BTreeMap<String, BTreeMap<String, Value>>;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyStatement {
    pub effect: PolicyEffect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    #[serde(default)]
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_actions: Vec<String>,
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_resources: Vec<String>,
    /// Supported AWS condition operators, context keys, and values. Unknown
    /// operators and keys are rejected during policy validation.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub conditions: PolicyConditions,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyDocument {
    pub version: String,
    pub statements: Vec<PolicyStatement>,
}

impl PolicyDocument {
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.version != POLICY_VERSION {
            return Err(DomainError::UnsupportedPolicyVersion(self.version.clone()));
        }
        if self.statements.is_empty() || self.statements.len() > 128 {
            return Err(DomainError::InvalidPolicy(
                "a policy requires between 1 and 128 statements".into(),
            ));
        }
        for statement in &self.statements {
            if statement.actions.is_empty() == statement.not_actions.is_empty()
                || statement.resources.is_empty() == statement.not_resources.is_empty()
                || statement.actions.len() > 128
                || statement.not_actions.len() > 128
                || statement.resources.len() > 128
                || statement.not_resources.len() > 128
            {
                return Err(DomainError::InvalidPolicy(
                    "each statement requires exactly one of Action/NotAction and Resource/NotResource (1..128 values each)".into(),
                ));
            }
            for pattern in statement
                .actions
                .iter()
                .chain(&statement.not_actions)
                .chain(&statement.resources)
                .chain(&statement.not_resources)
            {
                validate_pattern(pattern)?;
            }
            validate_policy_conditions(&statement.conditions)?;
        }
        Ok(())
    }

    /// Accept the supported identity-policy subset of the AWS JSON grammar.
    /// Unknown fields and unsupported conditions are rejected instead of
    /// being silently ignored.
    pub fn from_aws_json(value: Value) -> Result<Self, DomainError> {
        let aws: AwsPolicy = serde_json::from_value(value).map_err(|error| {
            DomainError::InvalidPolicy(format!("unsupported AWS policy: {error}"))
        })?;
        if let Some(version) = aws.version.as_deref()
            && version != "2012-10-17"
            && version != "2008-10-17"
        {
            return Err(DomainError::UnsupportedPolicyVersion(version.into()));
        }
        let document = Self {
            version: POLICY_VERSION.into(),
            statements: aws
                .statements
                .into_vec()
                .into_iter()
                .map(|statement| {
                    Ok(PolicyStatement {
                        effect: statement.effect,
                        sid: statement.sid,
                        actions: statement.actions.map_or_else(Vec::new, OneOrMany::into_vec),
                        not_actions: statement
                            .not_actions
                            .map_or_else(Vec::new, OneOrMany::into_vec),
                        resources: statement
                            .resources
                            .map_or_else(Vec::new, OneOrMany::into_vec),
                        not_resources: statement
                            .not_resources
                            .map_or_else(Vec::new, OneOrMany::into_vec),
                        conditions: parse_aws_conditions(statement.conditions)?,
                    })
                })
                .collect::<Result<_, DomainError>>()?,
        };
        document.validate()?;
        Ok(document)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany<T> {
    One(T),
    Many(Vec<T>),
}
impl<T> OneOrMany<T> {
    fn into_vec(self) -> Vec<T> {
        match self {
            Self::One(value) => vec![value],
            Self::Many(values) => values,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AwsPolicy {
    #[serde(rename = "Version")]
    version: Option<String>,
    #[serde(rename = "Statement")]
    statements: OneOrMany<AwsPolicyStatement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AwsPolicyStatement {
    #[serde(rename = "Sid")]
    sid: Option<String>,
    #[serde(rename = "Effect")]
    effect: PolicyEffect,
    #[serde(rename = "Action")]
    actions: Option<OneOrMany<String>>,
    #[serde(rename = "NotAction")]
    not_actions: Option<OneOrMany<String>>,
    #[serde(rename = "Resource")]
    resources: Option<OneOrMany<String>>,
    #[serde(rename = "NotResource")]
    not_resources: Option<OneOrMany<String>>,
    #[serde(
        rename = "Condition",
        default,
        deserialize_with = "deserialize_aws_conditions"
    )]
    conditions: Option<AwsPolicyConditions>,
}

fn deserialize_aws_conditions<'de, D>(
    deserializer: D,
) -> Result<Option<AwsPolicyConditions>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    BTreeMap::deserialize(deserializer).map(Some)
}

fn parse_aws_conditions(
    conditions: Option<AwsPolicyConditions>,
) -> Result<PolicyConditions, DomainError> {
    let Some(conditions) = conditions else {
        return Ok(BTreeMap::new());
    };
    if conditions.is_empty() {
        return Err(DomainError::InvalidPolicy(
            "Condition cannot be empty".into(),
        ));
    }
    conditions
        .into_iter()
        .map(|(operator, keys)| {
            let keys = keys
                .into_iter()
                .map(|(key, values)| {
                    let values = match values {
                        Value::Array(values) => values,
                        value => vec![value],
                    };
                    let values = values
                        .into_iter()
                        .map(|value| match value {
                            Value::String(s) => Ok(s),
                            Value::Number(n) if n.is_i64() || n.is_u64() => Ok(n.to_string()),
                            _ => Err(DomainError::InvalidPolicy(
                                "condition dates must be strings or whole Unix seconds".into(),
                            )),
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok((key, values))
                })
                .collect::<Result<BTreeMap<_, _>, DomainError>>()?;
            Ok((operator, keys))
        })
        .collect()
}

/// Parse the supported AWS date representation. Malformed or out-of-range
/// dates are rejected at write time, not treated as a nonmatching condition.
#[must_use]
pub fn parse_iam_condition_date(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(seconds) = value.parse::<i64>() {
        DateTime::from_timestamp(seconds, 0)
    } else {
        DateTime::parse_from_rfc3339(value)
            .ok()
            .map(|v| v.with_timezone(&Utc))
    }
}

fn validate_policy_conditions(conditions: &PolicyConditions) -> Result<(), DomainError> {
    if conditions.len() > 6 {
        return Err(DomainError::InvalidPolicy(
            "too many condition operators".into(),
        ));
    }
    for (operator, keys) in conditions {
        if !matches!(
            operator.as_str(),
            "DateEquals"
                | "DateNotEquals"
                | "DateLessThan"
                | "DateLessThanEquals"
                | "DateGreaterThan"
                | "DateGreaterThanEquals"
        ) {
            return Err(DomainError::InvalidPolicy(format!(
                "unsupported condition operator {operator}"
            )));
        }
        if keys.len() != 1 {
            return Err(DomainError::InvalidPolicy(
                "date conditions require exactly heterocloud:CurrentTime".into(),
            ));
        }
        for (key, values) in keys {
            if !(key.eq_ignore_ascii_case("heterocloud:CurrentTime")
                || key.eq_ignore_ascii_case("aws:CurrentTime"))
                || values.is_empty()
                || values.len() > 128
                || values
                    .iter()
                    .any(|v| v.len() > 64 || parse_iam_condition_date(v).is_none())
            {
                return Err(DomainError::InvalidPolicy(
                    "unsupported condition key or invalid date values".into(),
                ));
            }
        }
    }
    Ok(())
}

fn validate_pattern(pattern: &str) -> Result<(), DomainError> {
    if pattern.is_empty() || pattern.len() > 512 || pattern.chars().any(char::is_whitespace) {
        return Err(DomainError::InvalidPolicy(
            "policy patterns must be 1..512 non-whitespace characters".into(),
        ));
    }
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct IamPolicy {
    pub id: PolicyId,
    pub organization_id: OrganizationId,
    pub name: String,
    pub document: PolicyDocument,
    pub semantics_digest: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlowSpec {
    pub region: String,
    pub max_participants: u32,
    pub max_rooms: u32,
    #[serde(default)]
    pub rate_limit: FlowRateLimit,
    pub metadata: Value,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlowRateLimit {
    pub requests_per_second: u32,
    pub burst: u32,
}

impl Default for FlowRateLimit {
    fn default() -> Self {
        Self {
            requests_per_second: DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND,
            burst: DEFAULT_FLOW_RATE_LIMIT_BURST,
        }
    }
}

pub const DEFAULT_FLOW_MAX_ROOMS: u32 = 100;
pub const MAX_FLOW_ROOMS: u32 = 1_000_000;
pub const DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND: u32 = 20;
pub const DEFAULT_FLOW_RATE_LIMIT_BURST: u32 = 40;
pub const MAX_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND: u32 = 1_000;
pub const MAX_FLOW_RATE_LIMIT_BURST: u32 = 5_000;
pub const MAX_FLOW_PARTICIPANTS: u32 = 100_000;
pub const MAX_TENANT_SERVICES: u32 = 10_000;
pub const MAX_TENANT_FLOW_ROOMS: u64 = 100_000_000;

pub const MIN_SYOUYU_QUOTA_BYTES: u64 = 1_048_576;
pub const MAX_SYOUYU_QUOTA_BYTES: u64 = 10 * 1_024 * 1_024 * 1_024 * 1_024;
pub const MAX_SYOUYU_QUOTA_OBJECTS: u64 = 1_000_000_000;
pub const DEFAULT_SYOUYU_BUCKET_QUOTA_BYTES: u64 = 10 * 1_024 * 1_024 * 1_024;
pub const DEFAULT_SYOUYU_BUCKET_QUOTA_OBJECTS: u64 = 1_000_000;
pub const DEFAULT_SYOUYU_MAX_BUCKETS: u32 = 10;
pub const DEFAULT_SYOUYU_TOTAL_QUOTA_BYTES: u64 = 30 * 1_024 * 1_024 * 1_024;
pub const DEFAULT_SYOUYU_MAX_CREDENTIALS_PER_BUCKET: u32 = 10;
pub const DEFAULT_SYOUYU_MAX_TOTAL_CREDENTIALS: u32 = 1_000;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SyouyuSpec {
    pub region: String,
    pub bucket_name: String,
    pub quota_bytes: u64,
    pub quota_objects: u64,
    #[serde(default)]
    pub metadata: Value,
}

impl SyouyuSpec {
    pub fn validate(&self) -> Result<(), DomainError> {
        if self.region != SYOUYU_REGION {
            return Err(invalid_syouyu_spec(
                "region must be heteronet-global for the current Syouyu deployment",
            ));
        }
        validate_s3_bucket_name(&self.bucket_name)?;
        if !(MIN_SYOUYU_QUOTA_BYTES..=MAX_SYOUYU_QUOTA_BYTES).contains(&self.quota_bytes) {
            return Err(invalid_syouyu_spec(format!(
                "quota_bytes must be between {MIN_SYOUYU_QUOTA_BYTES} and {MAX_SYOUYU_QUOTA_BYTES}"
            )));
        }
        if !(1..=MAX_SYOUYU_QUOTA_OBJECTS).contains(&self.quota_objects) {
            return Err(invalid_syouyu_spec(format!(
                "quota_objects must be between 1 and {MAX_SYOUYU_QUOTA_OBJECTS}"
            )));
        }
        let metadata_bytes = serde_json::to_vec(&self.metadata)
            .map_err(|_| invalid_syouyu_spec("metadata must be valid JSON"))?;
        if metadata_bytes.len() > 64 * 1_024 {
            return Err(invalid_syouyu_spec(
                "metadata must not exceed 65536 serialized bytes",
            ));
        }
        Ok(())
    }
}

fn validate_s3_bucket_name(name: &str) -> Result<(), DomainError> {
    if !(3..=63).contains(&name.len())
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .as_bytes()
            .last()
            .is_some_and(u8::is_ascii_alphanumeric)
        || name.contains("..")
        || name.bytes().any(|byte| {
            !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && byte != b'-' && byte != b'.'
        })
        || name.parse::<std::net::IpAddr>().is_ok()
    {
        return Err(invalid_syouyu_spec(
            "bucket_name must be a 3..63 character lowercase S3 bucket name",
        ));
    }
    Ok(())
}

fn invalid_syouyu_spec(message: impl Into<String>) -> DomainError {
    DomainError::InvalidSyouyuSpec(message.into())
}

pub const MIN_FLASH_REPLICAS: u32 = 1;
pub const MAX_FLASH_REPLICAS: u32 = 100_000;
pub const MIN_FLASH_CPU_MILLIS: u32 = 10;
pub const MAX_FLASH_CPU_MILLIS: u32 = 100_000_000;
pub const MIN_FLASH_MEMORY_MIB: u32 = 16;
pub const MAX_FLASH_MEMORY_MIB: u32 = 1_048_576;
pub const MAX_FLASH_GPU_TYPE_LENGTH: usize = 63;
pub const MIN_FLASH_EPHEMERAL_STORAGE_GIB: u32 = 1;
pub const MAX_FLASH_EPHEMERAL_STORAGE_GIB: u32 = 1_000_000;
pub const DEFAULT_FLASH_MAX_REPLICAS_PER_SERVICE: u32 = 100;
pub const DEFAULT_FLASH_MAX_CPU_MILLIS_PER_VM: u32 = 4_000;
pub const DEFAULT_FLASH_MAX_MEMORY_MIB_PER_VM: u32 = 8_128;
pub const DEFAULT_FLASH_MAX_DISK_GIB_PER_VM: u32 = 10;
pub const DEFAULT_FLASH_EPHEMERAL_STORAGE_GIB: u32 = 10;
pub const DEFAULT_FLASH_ORGANIZATION_CPU_MILLIS: u64 = 20_000;
pub const DEFAULT_FLASH_ORGANIZATION_MEMORY_MIB: u64 = 32_768;
pub const DEFAULT_FLASH_ORGANIZATION_EPHEMERAL_STORAGE_GIB: u64 = 100;
pub const DEFAULT_FLASH_ORGANIZATION_REPLICAS: u64 = 100;
/// One thirtieth of the current 161-vCPU schedulable fleet for one week.
pub const DEFAULT_FLASH_WEEKLY_CPU_MILLICORE_SECONDS: u64 = 3_245_760_000;
/// One thirtieth of the current 137.39-GiB schedulable fleet for one week.
pub const DEFAULT_FLASH_WEEKLY_MEMORY_MIB_SECONDS: u64 = 2_836_280_317;
pub const DEFAULT_FLASH_WEEKLY_GPU_SECONDS: u64 = 40_320;
pub const MAX_FLASH_WEEKLY_CPU_MILLICORE_SECONDS: u64 = 3_153_600_000_000_000;
pub const MAX_FLASH_WEEKLY_MEMORY_MIB_SECONDS: u64 = 33_067_892_736_000;
pub const MAX_FLASH_WEEKLY_GPU_SECONDS: u64 = 31_536_000;
pub const DEFAULT_FLASH_IDLE_TIMEOUT_SECONDS: u32 = 900;
pub const MIN_FLASH_IDLE_TIMEOUT_SECONDS: u32 = 60;
pub const MAX_FLASH_IDLE_TIMEOUT_SECONDS: u32 = 86_400;
pub const MAX_FLASH_ORGANIZATION_CPU_MILLIS: u64 = 100_000_000;
pub const MAX_FLASH_ORGANIZATION_MEMORY_MIB: u64 = 1_048_576;
pub const MAX_FLASH_ORGANIZATION_EPHEMERAL_STORAGE_GIB: u64 = 1_000_000;
pub const MAX_FLASH_ORGANIZATION_REPLICAS: u64 = 100_000;
pub const MIN_FLASH_SERVICE_PORT: u16 = 30_000;
pub const MAX_FLASH_SERVICE_PORT: u16 = 32_767;
pub const MAX_FLASH_PORTS: usize = 16;
pub const MAX_FLASH_SOURCE_CIDRS: usize = 64;
pub const MAX_FLASH_DESTINATION_CIDRS: usize = 64;
pub const MAX_FLASH_REGION_LENGTH: usize = 63;
pub const MAX_FLASH_IMAGE_LENGTH: usize = 512;
pub const MAX_FLASH_PORT_NAME_LENGTH: usize = 63;
pub const MAX_FLASH_ENV_VARS: usize = 128;
pub const MAX_FLASH_SECRET_ENV: usize = 32;
pub const MAX_FLASH_ENV_KEY_LENGTH: usize = 253;
pub const MAX_FLASH_ENV_VALUE_LENGTH: usize = 16 * 1024;
pub const MAX_FLASH_COMMAND_PARTS: usize = 128;
pub const MAX_FLASH_ARGS: usize = 256;
pub const MAX_FLASH_PROCESS_VALUE_LENGTH: usize = 4 * 1024;
pub const MAX_FLASH_METADATA_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceQuotaLimits {
    pub flow: FlowQuotaLimits,
    pub flash: FlashQuotaLimits,
    pub registry: RegistryQuotaLimits,
    #[serde(default)]
    pub syouyu: SyouyuQuotaLimits,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlowQuotaLimits {
    pub max_services: u32,
    pub max_rooms_per_service: u32,
    pub max_total_rooms: u64,
    pub max_participants_per_service: u32,
    pub max_rate_limit_requests_per_second: u32,
    pub max_rate_limit_burst: u32,
    pub max_developer_credentials_per_service: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashQuotaLimits {
    pub max_services: u32,
    pub max_replicas_per_service: u32,
    pub max_cpu_millis_per_vm: u32,
    pub max_memory_mib_per_vm: u32,
    pub max_disk_gib_per_vm: u32,
    pub max_total_replicas: u64,
    pub max_total_cpu_millis: u64,
    pub max_total_memory_mib: u64,
    pub max_total_disk_gib: u64,
    #[serde(default = "default_flash_weekly_cpu_millicore_seconds")]
    pub max_weekly_cpu_millicore_seconds: u64,
    #[serde(default = "default_flash_weekly_memory_mib_seconds")]
    pub max_weekly_memory_mib_seconds: u64,
    #[serde(default = "default_flash_weekly_gpu_seconds")]
    pub max_weekly_gpu_seconds: u64,
}

const fn default_flash_weekly_cpu_millicore_seconds() -> u64 {
    DEFAULT_FLASH_WEEKLY_CPU_MILLICORE_SECONDS
}

const fn default_flash_weekly_memory_mib_seconds() -> u64 {
    DEFAULT_FLASH_WEEKLY_MEMORY_MIB_SECONDS
}

const fn default_flash_weekly_gpu_seconds() -> u64 {
    DEFAULT_FLASH_WEEKLY_GPU_SECONDS
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RegistryQuotaLimits {
    pub storage_gib: u32,
    pub max_credentials: u32,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SyouyuQuotaLimits {
    pub max_buckets: u32,
    pub max_bytes_per_bucket: u64,
    pub max_objects_per_bucket: u64,
    pub max_total_bytes: u64,
    pub max_credentials_per_bucket: u32,
    pub max_total_credentials: u32,
}

impl Default for SyouyuQuotaLimits {
    fn default() -> Self {
        Self {
            max_buckets: DEFAULT_SYOUYU_MAX_BUCKETS,
            max_bytes_per_bucket: DEFAULT_SYOUYU_BUCKET_QUOTA_BYTES,
            max_objects_per_bucket: DEFAULT_SYOUYU_BUCKET_QUOTA_OBJECTS,
            max_total_bytes: DEFAULT_SYOUYU_TOTAL_QUOTA_BYTES,
            max_credentials_per_bucket: DEFAULT_SYOUYU_MAX_CREDENTIALS_PER_BUCKET,
            max_total_credentials: DEFAULT_SYOUYU_MAX_TOTAL_CREDENTIALS,
        }
    }
}

impl Default for ResourceQuotaLimits {
    fn default() -> Self {
        Self {
            flow: FlowQuotaLimits {
                max_services: 100,
                max_rooms_per_service: MAX_FLOW_ROOMS,
                max_total_rooms: u64::from(MAX_FLOW_ROOMS),
                max_participants_per_service: MAX_FLOW_PARTICIPANTS,
                max_rate_limit_requests_per_second: MAX_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND,
                max_rate_limit_burst: MAX_FLOW_RATE_LIMIT_BURST,
                max_developer_credentials_per_service: 100,
            },
            flash: FlashQuotaLimits {
                max_services: 100,
                max_replicas_per_service: DEFAULT_FLASH_MAX_REPLICAS_PER_SERVICE,
                max_cpu_millis_per_vm: DEFAULT_FLASH_MAX_CPU_MILLIS_PER_VM,
                max_memory_mib_per_vm: DEFAULT_FLASH_MAX_MEMORY_MIB_PER_VM,
                max_disk_gib_per_vm: DEFAULT_FLASH_MAX_DISK_GIB_PER_VM,
                max_total_replicas: DEFAULT_FLASH_ORGANIZATION_REPLICAS,
                max_total_cpu_millis: DEFAULT_FLASH_ORGANIZATION_CPU_MILLIS,
                max_total_memory_mib: DEFAULT_FLASH_ORGANIZATION_MEMORY_MIB,
                max_total_disk_gib: DEFAULT_FLASH_ORGANIZATION_EPHEMERAL_STORAGE_GIB,
                max_weekly_cpu_millicore_seconds: DEFAULT_FLASH_WEEKLY_CPU_MILLICORE_SECONDS,
                max_weekly_memory_mib_seconds: DEFAULT_FLASH_WEEKLY_MEMORY_MIB_SECONDS,
                max_weekly_gpu_seconds: DEFAULT_FLASH_WEEKLY_GPU_SECONDS,
            },
            registry: RegistryQuotaLimits {
                storage_gib: 10,
                max_credentials: 10,
            },
            syouyu: SyouyuQuotaLimits::default(),
        }
    }
}

impl ResourceQuotaLimits {
    pub fn validate(&self) -> Result<(), DomainError> {
        let flow = &self.flow;
        if !(1..=MAX_TENANT_SERVICES).contains(&flow.max_services) {
            return Err(invalid_quota(
                "flow.max_services is outside the safety range",
            ));
        }
        if !(1..=MAX_FLOW_ROOMS).contains(&flow.max_rooms_per_service)
            || flow.max_total_rooms < u64::from(flow.max_rooms_per_service)
            || flow.max_total_rooms > MAX_TENANT_FLOW_ROOMS
        {
            return Err(invalid_quota(
                "Flow room limits are inconsistent or outside the safety range",
            ));
        }
        if !(1..=MAX_FLOW_PARTICIPANTS).contains(&flow.max_participants_per_service) {
            return Err(invalid_quota(
                "flow.max_participants_per_service is outside the safety range",
            ));
        }
        if !(1..=MAX_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND)
            .contains(&flow.max_rate_limit_requests_per_second)
            || !(1..=MAX_FLOW_RATE_LIMIT_BURST).contains(&flow.max_rate_limit_burst)
            || flow.max_rate_limit_burst < flow.max_rate_limit_requests_per_second
        {
            return Err(invalid_quota(
                "Flow API rate limits are inconsistent or outside the safety range",
            ));
        }
        if !(1..=10_000).contains(&flow.max_developer_credentials_per_service) {
            return Err(invalid_quota(
                "flow.max_developer_credentials_per_service is outside the safety range",
            ));
        }

        let syouyu = &self.syouyu;
        if !(1..=MAX_TENANT_SERVICES).contains(&syouyu.max_buckets) {
            return Err(invalid_quota(
                "syouyu.max_buckets is outside the safety range",
            ));
        }
        if !(MIN_SYOUYU_QUOTA_BYTES..=MAX_SYOUYU_QUOTA_BYTES).contains(&syouyu.max_bytes_per_bucket)
            || syouyu.max_total_bytes < syouyu.max_bytes_per_bucket
            || syouyu.max_total_bytes > MAX_SYOUYU_QUOTA_BYTES
        {
            return Err(invalid_quota(
                "Syouyu byte limits are inconsistent or outside the safety range",
            ));
        }
        if !(1..=MAX_SYOUYU_QUOTA_OBJECTS).contains(&syouyu.max_objects_per_bucket) {
            return Err(invalid_quota(
                "syouyu.max_objects_per_bucket is outside the safety range",
            ));
        }
        if !(1..=10_000).contains(&syouyu.max_credentials_per_bucket)
            || syouyu.max_total_credentials < syouyu.max_credentials_per_bucket
            || syouyu.max_total_credentials > 1_000_000
        {
            return Err(invalid_quota(
                "Syouyu credential limits are inconsistent or outside the safety range",
            ));
        }

        let flash = &self.flash;
        if !(1..=MAX_TENANT_SERVICES).contains(&flash.max_services) {
            return Err(invalid_quota(format!(
                "flash.max_services must be between 1 and {MAX_TENANT_SERVICES}"
            )));
        }
        if !(MIN_FLASH_REPLICAS..=MAX_FLASH_REPLICAS).contains(&flash.max_replicas_per_service) {
            return Err(invalid_quota(format!(
                "flash.max_replicas_per_service must be between {MIN_FLASH_REPLICAS} and {MAX_FLASH_REPLICAS}"
            )));
        }
        if !(MIN_FLASH_CPU_MILLIS..=MAX_FLASH_CPU_MILLIS).contains(&flash.max_cpu_millis_per_vm) {
            return Err(invalid_quota(format!(
                "flash.max_cpu_millis_per_vm must be between {MIN_FLASH_CPU_MILLIS} and {MAX_FLASH_CPU_MILLIS}"
            )));
        }
        if !(MIN_FLASH_MEMORY_MIB..=MAX_FLASH_MEMORY_MIB).contains(&flash.max_memory_mib_per_vm) {
            return Err(invalid_quota(format!(
                "flash.max_memory_mib_per_vm must be between {MIN_FLASH_MEMORY_MIB} and {MAX_FLASH_MEMORY_MIB}"
            )));
        }
        if !(MIN_FLASH_EPHEMERAL_STORAGE_GIB..=MAX_FLASH_EPHEMERAL_STORAGE_GIB)
            .contains(&flash.max_disk_gib_per_vm)
        {
            return Err(invalid_quota(format!(
                "flash.max_disk_gib_per_vm must be between {MIN_FLASH_EPHEMERAL_STORAGE_GIB} and {MAX_FLASH_EPHEMERAL_STORAGE_GIB}"
            )));
        }
        if !(u64::from(flash.max_replicas_per_service)..=MAX_FLASH_ORGANIZATION_REPLICAS)
            .contains(&flash.max_total_replicas)
        {
            return Err(invalid_quota(format!(
                "flash.max_total_replicas must be between {} and {MAX_FLASH_ORGANIZATION_REPLICAS}",
                flash.max_replicas_per_service,
            )));
        }
        if !(u64::from(flash.max_cpu_millis_per_vm)..=MAX_FLASH_ORGANIZATION_CPU_MILLIS)
            .contains(&flash.max_total_cpu_millis)
        {
            return Err(invalid_quota(format!(
                "flash.max_total_cpu_millis must be between {} and {MAX_FLASH_ORGANIZATION_CPU_MILLIS}",
                flash.max_cpu_millis_per_vm,
            )));
        }
        if !(u64::from(flash.max_memory_mib_per_vm)..=MAX_FLASH_ORGANIZATION_MEMORY_MIB)
            .contains(&flash.max_total_memory_mib)
        {
            return Err(invalid_quota(format!(
                "flash.max_total_memory_mib must be between {} and {MAX_FLASH_ORGANIZATION_MEMORY_MIB}",
                flash.max_memory_mib_per_vm,
            )));
        }
        if !(u64::from(flash.max_disk_gib_per_vm)..=MAX_FLASH_ORGANIZATION_EPHEMERAL_STORAGE_GIB)
            .contains(&flash.max_total_disk_gib)
        {
            return Err(invalid_quota(format!(
                "flash.max_total_disk_gib must be between {} and {MAX_FLASH_ORGANIZATION_EPHEMERAL_STORAGE_GIB}",
                flash.max_disk_gib_per_vm,
            )));
        }
        if flash.max_weekly_gpu_seconds > MAX_FLASH_WEEKLY_GPU_SECONDS {
            return Err(invalid_quota(format!(
                "flash.max_weekly_gpu_seconds must be between 0 and {MAX_FLASH_WEEKLY_GPU_SECONDS}"
            )));
        }
        if flash.max_weekly_cpu_millicore_seconds > MAX_FLASH_WEEKLY_CPU_MILLICORE_SECONDS {
            return Err(invalid_quota(format!(
                "flash.max_weekly_cpu_millicore_seconds must be between 0 and {MAX_FLASH_WEEKLY_CPU_MILLICORE_SECONDS}"
            )));
        }
        if flash.max_weekly_memory_mib_seconds > MAX_FLASH_WEEKLY_MEMORY_MIB_SECONDS {
            return Err(invalid_quota(format!(
                "flash.max_weekly_memory_mib_seconds must be between 0 and {MAX_FLASH_WEEKLY_MEMORY_MIB_SECONDS}"
            )));
        }
        if !(1..=10_240).contains(&self.registry.storage_gib) {
            return Err(invalid_quota(
                "registry.storage_gib must be between 1 and 10240",
            ));
        }
        if !(1..=1_000).contains(&self.registry.max_credentials) {
            return Err(invalid_quota(
                "registry.max_credentials must be between 1 and 1000",
            ));
        }
        Ok(())
    }
}

fn invalid_quota(message: impl Into<String>) -> DomainError {
    DomainError::InvalidResourceQuota(message.into())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlashProtocol {
    Tcp,
    Udp,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashPort {
    pub name: String,
    pub protocol: FlashProtocol,
    pub container_port: u16,
    #[serde(default)]
    pub service_port: u16,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlashExposureType {
    Internal,
    Public,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlashTrafficMode {
    Forwarded,
    Direct,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashEndpointMode {
    #[default]
    Ip,
    LoadBalancer,
    Web,
}

impl FlashEndpointMode {
    fn is_ip(&self) -> bool {
        *self == Self::Ip
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashExposure {
    #[serde(rename = "type")]
    pub exposure_type: FlashExposureType,
    pub traffic_mode: FlashTrafficMode,
    #[serde(default, skip_serializing_if = "FlashEndpointMode::is_ip")]
    pub endpoint_mode: FlashEndpointMode,
    #[serde(default)]
    pub allowed_source_cidrs: Vec<String>,
    #[serde(default)]
    pub denied_source_cidrs: Vec<String>,
    /// Optional browser authentication at the HTTP/HTTPS load balancer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authentication: Option<FlashOidcAuthentication>,
}

/// Client credentials are written separately; specifications contain only a reference.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashOidcAuthentication {
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret_ref: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

impl FlashOidcAuthentication {
    pub fn validate(&self) -> Result<(), DomainError> {
        let issuer = url::Url::parse(&self.issuer_url)
            .map_err(|_| oidc_error("issuer_url must be an absolute HTTPS issuer URL"))?;
        if self.issuer_url.len() > 2048
            || issuer.scheme() != "https"
            || issuer.host_str().is_none()
            || !issuer.username().is_empty()
            || issuer.password().is_some()
            || issuer.query().is_some()
            || issuer.fragment().is_some()
            || self.issuer_url.chars().any(char::is_whitespace)
            || self.issuer_url.chars().any(char::is_control)
        {
            return Err(oidc_error(
                "issuer_url must be HTTPS without credentials, query or fragment",
            ));
        }
        if self.client_id.is_empty()
            || self.client_id.len() > 256
            || self.client_id.chars().any(char::is_control)
        {
            return Err(oidc_error(
                "OIDC client_id must contain 1 to 256 characters without controls",
            ));
        }
        if self.client_secret_ref.is_empty()
            || self.client_secret_ref.len() > 63
            || !self.client_secret_ref.as_bytes()[0].is_ascii_alphanumeric()
            || !self.client_secret_ref.as_bytes()[self.client_secret_ref.len() - 1]
                .is_ascii_alphanumeric()
            || self
                .client_secret_ref
                .bytes()
                .any(|b| !b.is_ascii_lowercase() && !b.is_ascii_digit() && b != b'-')
        {
            return Err(oidc_error(
                "client_secret_ref must be a lowercase DNS label of at most 63 characters",
            ));
        }
        if self.scopes.len() > 16
            || self.scopes.iter().any(|scope| {
                scope.is_empty()
                    || scope.len() > 128
                    || scope
                        .bytes()
                        .any(|b| !(0x21..=0x7e).contains(&b) || b == b'"' || b == b'\\')
            })
            || self
                .scopes
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != self.scopes.len()
        {
            return Err(oidc_error(
                "OIDC scopes must be at most 16 unique nonempty scope tokens",
            ));
        }
        Ok(())
    }
}

fn oidc_error(message: &str) -> DomainError {
    invalid_flash_spec(message)
}

/// Explicit, bilateral access to public Flash TCP/UDP ports within the cluster.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashPublicPeers {
    #[serde(default)]
    pub ingress: FlashPeerRule,
    #[serde(default)]
    pub egress: FlashPeerRule,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashPeerRule {
    pub mode: FlashPeerMode,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub service_ids: Vec<uuid::Uuid>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FlashPeerMode {
    #[default]
    Disabled,
    SameOrganization,
    Selected,
    All,
}

impl FlashPublicPeers {
    pub fn validate(&self, public_transport: bool, can_send: bool) -> Result<(), &'static str> {
        for rule in [&self.ingress, &self.egress] {
            if rule.mode == FlashPeerMode::Selected {
                let mut seen = std::collections::BTreeSet::new();
                if !(1..=64).contains(&rule.service_ids.len())
                    || rule
                        .service_ids
                        .iter()
                        .any(|id| id.is_nil() || !seen.insert(id))
                {
                    return Err(
                        "public_peers selected requires 1 to 64 distinct non-nil service UUIDs",
                    );
                }
            } else if !rule.service_ids.is_empty() {
                return Err("public_peers service_ids require selected mode");
            }
        }
        if self.ingress.mode != FlashPeerMode::Disabled && !public_transport {
            return Err(
                "public_peers ingress requires published TCP/UDP ports on an ip or load_balancer endpoint",
            );
        }
        if self.egress.mode != FlashPeerMode::Disabled && !can_send {
            return Err("public_peers egress requires outbound traffic to be enabled");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FlashEgressMode {
    Disabled,
    Restricted,
    #[default]
    Internet,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashEgress {
    #[serde(default)]
    pub mode: FlashEgressMode,
    #[serde(default)]
    pub allow_same_organization: bool,
    #[serde(default)]
    pub allowed_destination_cidrs: Vec<String>,
    #[serde(default)]
    pub denied_destination_cidrs: Vec<String>,
}

impl Default for FlashEgress {
    fn default() -> Self {
        Self {
            mode: FlashEgressMode::Internet,
            allow_same_organization: false,
            allowed_destination_cidrs: Vec::new(),
            denied_destination_cidrs: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashSpec {
    pub region: String,
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<DeploymentPolicy>,
    /// IAM service account assumed only by this workload; no fixed API key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_role: Option<uuid::Uuid>,
    pub replicas: u32,
    /// Explicit operator stop; preserves the service and its persistent home.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// SSH is denied unless explicitly enabled. None preserves compatibility
    /// with older clients that do not send this field when updating a service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autoscaling: Option<FlashAutoscaling>,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_type: Option<String>,
    #[serde(default = "default_flash_ephemeral_storage_gib")]
    pub ephemeral_storage_gib: u32,
    /// Optional writable container filesystem size; the remainder of the
    /// disk budget is available for the persistent home volume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rootfs_storage_gib: Option<u32>,
    /// Optional persistent /root allocation within the total disk budget.
    /// Existing volumes are expanded in place and never shrunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_storage_gib: Option<u32>,
    /// Immutable source of a new persistent disk; never overwrites an existing disk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore_from_backup_id: Option<Uuid>,
    pub ports: Vec<FlashPort>,
    pub exposure: FlashExposure,
    #[serde(default)]
    pub egress: FlashEgress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_peers: Option<FlashPublicPeers>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<FlashVpcAttachment>,
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_env: BTreeMap<String, String>,
    /// Kept for existing services; converted to environment variable names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_files: BTreeMap<String, String>,
    pub command: Vec<String>,
    pub args: Vec<String>,
    pub metadata: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlashAutoscaling {
    pub min_replicas: u32,
    pub max_replicas: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_cpu_utilization_percent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_memory_utilization_percent: Option<u32>,
    #[serde(
        default = "default_flash_idle_timeout_seconds",
        skip_serializing_if = "is_default_flash_idle_timeout_seconds"
    )]
    pub idle_timeout_seconds: u32,
}

impl FlashSpec {
    /// Quota reservation includes the full autoscaling ceiling, not current replicas.
    pub fn reserved_replicas(&self) -> u32 {
        self.autoscaling
            .as_ref()
            .map_or(self.replicas, |scaling| scaling.max_replicas)
    }

    pub fn validate(&self) -> Result<(), DomainError> {
        self.validate_inner(true)
    }

    pub fn validate_request(&self) -> Result<(), DomainError> {
        self.validate_inner(false)
    }

    fn validate_inner(&self, require_assigned_service_ports: bool) -> Result<(), DomainError> {
        if let Some(peers) = &self.public_peers {
            peers
                .validate(
                    self.exposure.exposure_type == FlashExposureType::Public
                        && self.exposure.endpoint_mode != FlashEndpointMode::Web
                        && !self.ports.is_empty(),
                    self.egress.mode != FlashEgressMode::Disabled,
                )
                .map_err(invalid_flash_spec)?;
        }
        if let Some(policy) = &self.deployment {
            policy.validate().map_err(invalid_flash_spec)?;
        }
        if self.region.is_empty()
            || self.region.len() > MAX_FLASH_REGION_LENGTH
            || self
                .region
                .bytes()
                .any(|byte| !byte.is_ascii_lowercase() && !byte.is_ascii_digit() && byte != b'-')
            || self.region.starts_with('-')
            || self.region.ends_with('-')
        {
            return Err(invalid_flash_spec(format!(
                "region must be a 1..{MAX_FLASH_REGION_LENGTH} character lowercase DNS label"
            )));
        }
        if self.image.is_empty()
            || self.image.len() > MAX_FLASH_IMAGE_LENGTH
            || self.image.chars().any(char::is_whitespace)
            || self.image.chars().any(char::is_control)
        {
            return Err(invalid_flash_spec(
                "image must be a 1..512 character container image reference without whitespace",
            ));
        }
        if !(MIN_FLASH_REPLICAS..=MAX_FLASH_REPLICAS).contains(&self.replicas) {
            return Err(invalid_flash_spec(format!(
                "replicas must be between {MIN_FLASH_REPLICAS} and {MAX_FLASH_REPLICAS}"
            )));
        }
        if let Some(scaling) = &self.autoscaling {
            if scaling.max_replicas < scaling.min_replicas
                || !(scaling.min_replicas.max(1)..=scaling.max_replicas).contains(&self.replicas)
            {
                return Err(invalid_flash_spec(
                    "autoscaling requires min_replicas >= 0, max_replicas >= min_replicas, and replicas within these bounds",
                ));
            }
            if scaling.min_replicas == 0 && self.exposure.endpoint_mode != FlashEndpointMode::Web {
                return Err(invalid_flash_spec(
                    "min_replicas=0 requires the HTTP/HTTPS web endpoint mode",
                ));
            }
            if !(MIN_FLASH_IDLE_TIMEOUT_SECONDS..=MAX_FLASH_IDLE_TIMEOUT_SECONDS)
                .contains(&scaling.idle_timeout_seconds)
            {
                return Err(invalid_flash_spec(format!(
                    "idle_timeout_seconds must be between {MIN_FLASH_IDLE_TIMEOUT_SECONDS} and {MAX_FLASH_IDLE_TIMEOUT_SECONDS}"
                )));
            }
            let targets = [
                scaling.target_cpu_utilization_percent,
                scaling.target_memory_utilization_percent,
            ];
            if targets.iter().all(Option::is_none)
                || targets
                    .into_iter()
                    .flatten()
                    .any(|target| !(1..=100).contains(&target))
            {
                return Err(invalid_flash_spec(
                    "autoscaling requires at least one CPU or memory utilization target, each between 1 and 100",
                ));
            }
        }
        if !(MIN_FLASH_CPU_MILLIS..=MAX_FLASH_CPU_MILLIS).contains(&self.cpu_millis) {
            return Err(invalid_flash_spec(format!(
                "cpu_millis must be between {MIN_FLASH_CPU_MILLIS} and {MAX_FLASH_CPU_MILLIS}"
            )));
        }
        if !(MIN_FLASH_MEMORY_MIB..=MAX_FLASH_MEMORY_MIB).contains(&self.memory_mib) {
            return Err(invalid_flash_spec(format!(
                "memory_mib must be between {MIN_FLASH_MEMORY_MIB} and {MAX_FLASH_MEMORY_MIB}"
            )));
        }
        if self
            .gpu_type
            .as_deref()
            .is_some_and(|gpu_type| !valid_flash_gpu_type(gpu_type))
        {
            return Err(invalid_flash_spec(format!(
                "gpu_type must be a lowercase DNS label of at most {MAX_FLASH_GPU_TYPE_LENGTH} bytes"
            )));
        }
        if self.gpu_type.is_some()
            && (self.replicas != 1
                || self
                    .autoscaling
                    .as_ref()
                    .is_some_and(|scaling| scaling.max_replicas != 1))
        {
            return Err(invalid_flash_spec(
                "GPU services require replicas=1 and autoscaling.max_replicas=1",
            ));
        }
        if !(MIN_FLASH_EPHEMERAL_STORAGE_GIB..=MAX_FLASH_EPHEMERAL_STORAGE_GIB)
            .contains(&self.ephemeral_storage_gib)
        {
            return Err(invalid_flash_spec(format!(
                "ephemeral_storage_gib must be between {MIN_FLASH_EPHEMERAL_STORAGE_GIB} and {MAX_FLASH_EPHEMERAL_STORAGE_GIB}"
            )));
        }
        if self
            .rootfs_storage_gib
            .is_some_and(|rootfs| rootfs == 0 || rootfs >= self.ephemeral_storage_gib)
        {
            return Err(invalid_flash_spec(
                "rootfs_storage_gib must be at least 1 and less than ephemeral_storage_gib",
            ));
        }
        if self.persistent_storage_gib.is_some_and(|persistent| {
            persistent == 0
                || u64::from(persistent) + u64::from(self.rootfs_storage_gib.unwrap_or(1))
                    >= u64::from(self.ephemeral_storage_gib)
        }) {
            return Err(invalid_flash_spec(
                "persistent_storage_gib must be at least 1 and leave room for the image and container filesystem within ephemeral_storage_gib",
            ));
        }
        if self.ports.len() > MAX_FLASH_PORTS {
            return Err(invalid_flash_spec(format!(
                "ports must contain at most {MAX_FLASH_PORTS} entries"
            )));
        }
        let mut port_names = BTreeSet::new();
        let mut service_ports = BTreeSet::new();
        for port in &self.ports {
            if !valid_flash_port_name(&port.name) {
                return Err(invalid_flash_spec(
                    "port names must be unique lowercase DNS labels of at most 63 characters",
                ));
            }
            if !port_names.insert(port.name.as_str()) {
                return Err(invalid_flash_spec("port names must be unique"));
            }
            if port.container_port == 0 {
                return Err(invalid_flash_spec(
                    "container_port must be between 1 and 65535",
                ));
            }
            if require_assigned_service_ports
                && (if self.network.is_some()
                    && self.exposure.exposure_type == FlashExposureType::Internal
                {
                    port.service_port != port.container_port
                } else {
                    !(MIN_FLASH_SERVICE_PORT..=MAX_FLASH_SERVICE_PORT).contains(&port.service_port)
                })
            {
                return Err(invalid_flash_spec(format!(
                    "service_port must be assigned between {MIN_FLASH_SERVICE_PORT} and {MAX_FLASH_SERVICE_PORT}"
                )));
            }
            if require_assigned_service_ports
                && !service_ports.insert((port.protocol, port.service_port))
            {
                return Err(invalid_flash_spec(
                    "service_port must be unique within each protocol",
                ));
            }
        }
        if self.exposure.exposure_type == FlashExposureType::Internal
            && self.exposure.traffic_mode != FlashTrafficMode::Forwarded
        {
            return Err(invalid_flash_spec(
                "internal exposure requires forwarded traffic_mode",
            ));
        }
        if matches!(
            self.exposure.endpoint_mode,
            FlashEndpointMode::LoadBalancer | FlashEndpointMode::Web
        ) && (self.exposure.exposure_type != FlashExposureType::Public
            || self.exposure.traffic_mode != FlashTrafficMode::Forwarded)
        {
            return Err(invalid_flash_spec(
                "load_balancer and web endpoint_mode require public exposure and forwarded traffic_mode",
            ));
        }
        if let Some(authentication) = &self.exposure.authentication {
            if self.exposure.endpoint_mode != FlashEndpointMode::Web {
                return Err(invalid_flash_spec(
                    "OIDC authentication requires the HTTP/HTTPS web endpoint mode",
                ));
            }
            authentication.validate()?;
        }
        if self.exposure.endpoint_mode == FlashEndpointMode::Web {
            if self.ports.len() != 1 || self.ports[0].protocol != FlashProtocol::Tcp {
                return Err(invalid_flash_spec(
                    "web endpoint_mode requires exactly one TCP port",
                ));
            }
            // Gateway forwarding does not preserve the client IP for network-layer ACLs.
            if !self.exposure.allowed_source_cidrs.is_empty()
                || !self.exposure.denied_source_cidrs.is_empty()
            {
                return Err(invalid_flash_spec(
                    "web endpoint_mode does not support allowed_source_cidrs or denied_source_cidrs",
                ));
            }
        }
        validate_flash_source_cidrs("allowed_source_cidrs", &self.exposure.allowed_source_cidrs)?;
        validate_flash_source_cidrs("denied_source_cidrs", &self.exposure.denied_source_cidrs)?;
        validate_flash_egress(&self.egress)?;
        if let Some(network) = &self.network {
            network.validate()?;
            if self.egress.allow_same_organization {
                return Err(invalid_flash_spec(
                    "VPC attachments use VPC connection rules; allow_same_organization must be false",
                ));
            }
        }
        if self.env.len() > MAX_FLASH_ENV_VARS {
            return Err(invalid_flash_spec(format!(
                "env must contain at most {MAX_FLASH_ENV_VARS} entries"
            )));
        }
        for (name, value) in &self.env {
            if !valid_flash_env_name(name) {
                return Err(invalid_flash_spec(
                    "environment variable names must be valid C identifiers",
                ));
            }
            if value.len() > MAX_FLASH_ENV_VALUE_LENGTH || value.contains('\0') {
                return Err(invalid_flash_spec(format!(
                    "environment variable values must be at most {MAX_FLASH_ENV_VALUE_LENGTH} bytes and cannot contain NUL"
                )));
            }
        }
        let secret_env = self.effective_secret_env()?;
        if secret_env.len() > MAX_FLASH_SECRET_ENV {
            return Err(invalid_flash_spec(format!(
                "secret_env must contain at most {MAX_FLASH_SECRET_ENV} entries"
            )));
        }
        for (file_name, secret_name) in &self.secret_files {
            if !valid_flash_port_name(file_name) || !valid_flash_port_name(secret_name) {
                return Err(invalid_flash_spec(
                    "secret_files names must be lowercase DNS labels of at most 63 bytes",
                ));
            }
        }
        if self.task_role.is_some()
            && [
                "HETEROCLOUD_ENDPOINT",
                "HETEROCLOUD_ORGANIZATION_ID",
                "HETEROCLOUD_WORKLOAD_TOKEN_FILE",
            ]
            .iter()
            .any(|key| self.env.contains_key(*key) || secret_env.contains_key(*key))
        {
            return Err(invalid_flash_spec(
                "task_role reserves the HeteroCloud workload identity environment settings",
            ));
        }
        for (env_name, secret_name) in &secret_env {
            if !valid_flash_env_name(env_name) || !valid_flash_port_name(secret_name) {
                return Err(invalid_flash_spec(
                    "secret_env must map valid environment variable names to secret names",
                ));
            }
            if self.env.contains_key(env_name) {
                return Err(invalid_flash_spec(format!(
                    "environment variable {env_name} is configured as both plain text and a secret"
                )));
            }
        }
        validate_process_values("command", &self.command, MAX_FLASH_COMMAND_PARTS)?;
        validate_process_values("args", &self.args, MAX_FLASH_ARGS)?;
        let metadata_bytes = serde_json::to_vec(&self.metadata)
            .map_err(|_| invalid_flash_spec("metadata must be valid JSON"))?;
        if metadata_bytes.len() > MAX_FLASH_METADATA_BYTES {
            return Err(invalid_flash_spec(format!(
                "metadata must not exceed {MAX_FLASH_METADATA_BYTES} serialized bytes"
            )));
        }
        Ok(())
    }

    pub fn effective_secret_env(&self) -> Result<BTreeMap<String, String>, DomainError> {
        let mut effective = self.secret_env.clone();
        for (file_name, secret_name) in &self.secret_files {
            let env_name = file_name.to_ascii_uppercase().replace('-', "_");
            if effective
                .insert(env_name.clone(), secret_name.clone())
                .is_some()
            {
                return Err(invalid_flash_spec(format!(
                    "secret environment variable {env_name} is configured more than once"
                )));
            }
        }
        Ok(effective)
    }
}

fn validate_flash_source_cidrs(field: &str, values: &[String]) -> Result<(), DomainError> {
    parse_flash_cidrs(field, values, MAX_FLASH_SOURCE_CIDRS).map(|_| ())
}

fn validate_flash_egress(egress: &FlashEgress) -> Result<(), DomainError> {
    let allowed = parse_flash_cidrs(
        "allowed_destination_cidrs",
        &egress.allowed_destination_cidrs,
        MAX_FLASH_DESTINATION_CIDRS,
    )?;
    parse_flash_cidrs(
        "denied_destination_cidrs",
        &egress.denied_destination_cidrs,
        MAX_FLASH_DESTINATION_CIDRS,
    )?;
    if egress.mode != FlashEgressMode::Restricted && !allowed.is_empty() {
        return Err(invalid_flash_spec(
            "allowed_destination_cidrs requires restricted egress mode",
        ));
    }
    let protected = [
        "::/128",
        "::1/128",
        "0.0.0.0/8",
        "10.0.0.0/8",
        "100.64.0.0/10",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "172.16.0.0/12",
        "192.0.0.0/24",
        "192.88.99.0/24",
        "192.168.0.0/16",
        "198.18.0.0/15",
        "224.0.0.0/3",
        "fc00::/7",
        "fe80::/10",
        "ff00::/8",
    ]
    .into_iter()
    .map(str::parse::<IpNet>)
    .collect::<Result<Vec<_>, _>>()
    .map_err(|_| invalid_flash_spec("protected destination CIDR configuration is invalid"))?;
    if let Some(network) = allowed.iter().find(|network| {
        protected
            .iter()
            .any(|protected| network.contains(protected) || protected.contains(*network))
    }) {
        return Err(invalid_flash_spec(format!(
            "allowed destination {network} overlaps a protected private or infrastructure network"
        )));
    }
    Ok(())
}

fn parse_flash_cidrs(
    field: &str,
    values: &[String],
    maximum: usize,
) -> Result<Vec<IpNet>, DomainError> {
    if values.len() > maximum {
        return Err(invalid_flash_spec(format!(
            "{field} must contain at most {maximum} entries"
        )));
    }
    let mut normalized = BTreeSet::new();
    for value in values {
        if value.is_empty() || value.trim() != value {
            return Err(invalid_flash_spec(format!(
                "{field} entries must be trimmed IP addresses or CIDRs"
            )));
        }
        let network = value
            .parse::<IpNet>()
            .or_else(|_| value.parse::<std::net::IpAddr>().map(IpNet::from))
            .map_err(|_| {
                invalid_flash_spec(format!(
                    "{field} entry {value:?} must be an IPv4/IPv6 address or CIDR"
                ))
            })?
            .trunc();
        if !normalized.insert(network) {
            return Err(invalid_flash_spec(format!(
                "{field} must not contain duplicate networks"
            )));
        }
    }
    Ok(normalized.into_iter().collect())
}

const fn default_flash_ephemeral_storage_gib() -> u32 {
    DEFAULT_FLASH_EPHEMERAL_STORAGE_GIB
}

const fn default_flash_idle_timeout_seconds() -> u32 {
    DEFAULT_FLASH_IDLE_TIMEOUT_SECONDS
}

const fn is_default_flash_idle_timeout_seconds(value: &u32) -> bool {
    *value == DEFAULT_FLASH_IDLE_TIMEOUT_SECONDS
}

fn valid_flash_port_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FLASH_PORT_NAME_LENGTH
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .as_bytes()
            .last()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

#[must_use]
pub fn valid_flash_gpu_type(gpu_type: &str) -> bool {
    !gpu_type.is_empty()
        && gpu_type.len() <= MAX_FLASH_GPU_TYPE_LENGTH
        && gpu_type
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        && !gpu_type.starts_with('-')
        && !gpu_type.ends_with('-')
}

fn valid_flash_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_FLASH_ENV_KEY_LENGTH
        && name
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn validate_process_values(
    field: &str,
    values: &[String],
    maximum_parts: usize,
) -> Result<(), DomainError> {
    if values.len() > maximum_parts {
        return Err(invalid_flash_spec(format!(
            "{field} must contain at most {maximum_parts} entries"
        )));
    }
    if values.iter().any(|value| {
        value.is_empty() || value.len() > MAX_FLASH_PROCESS_VALUE_LENGTH || value.contains('\0')
    }) {
        return Err(invalid_flash_spec(format!(
            "{field} entries must be non-empty, at most {MAX_FLASH_PROCESS_VALUE_LENGTH} bytes, and cannot contain NUL"
        )));
    }
    Ok(())
}

fn invalid_flash_spec(message: impl Into<String>) -> DomainError {
    DomainError::InvalidFlashSpec(message.into())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceState {
    Provisioning,
    Ready,
    Updating,
    Deleting,
    Error,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ServiceInstance {
    pub id: ServiceInstanceId,
    pub organization_id: OrganizationId,
    pub project_id: ProjectId,
    pub provider: String,
    pub name: String,
    pub generation: i64,
    pub state: ServiceState,
    pub spec: Value,
    pub status: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Error)]
pub enum DomainError {
    #[error("invalid VPC spec: {0}")]
    InvalidVpcSpec(String),
    #[error("invalid resource quota: {0}")]
    InvalidResourceQuota(String),

    #[error("invalid Flash spec: {0}")]
    InvalidFlashSpec(String),
    #[error("invalid Syouyu spec: {0}")]
    InvalidSyouyuSpec(String),
    #[error("invalid policy: {0}")]
    InvalidPolicy(String),
    #[error("unsupported policy version: {0}")]
    UnsupportedPolicyVersion(String),
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        DEFAULT_FLOW_MAX_ROOMS, DEFAULT_FLOW_RATE_LIMIT_BURST,
        DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND, DomainError, FlashEgress, FlashEgressMode,
        FlashExposure, FlashExposureType, FlashPort, FlashProtocol, FlashSpec, FlashTrafficMode,
        FlowRateLimit, FlowSpec, MAX_FLASH_EPHEMERAL_STORAGE_GIB, MIN_FLASH_SERVICE_PORT,
        POLICY_VERSION, PolicyDocument, PolicyEffect, PolicyStatement, ResourceQuotaLimits,
        SyouyuSpec,
    };

    #[test]
    fn flow_spec_requires_an_explicit_room_limit() {
        let missing = serde_json::from_value::<FlowSpec>(json!({
            "region": "heteronet-global",
            "max_participants": 100,
            "rate_limit": {
                "requests_per_second": DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND,
                "burst": DEFAULT_FLOW_RATE_LIMIT_BURST
            },
            "metadata": {}
        }));
        assert!(missing.is_err());

        let spec = serde_json::from_value::<FlowSpec>(json!({
            "region": "heteronet-global",
            "max_participants": 100,
            "max_rooms": DEFAULT_FLOW_MAX_ROOMS,
            "rate_limit": {
                "requests_per_second": DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND,
                "burst": DEFAULT_FLOW_RATE_LIMIT_BURST
            },
            "metadata": {}
        }));
        assert_eq!(spec.ok().map(|spec| spec.max_rooms), Some(100));
    }

    #[test]
    fn flow_rate_limit_is_explicit_and_structured() {
        let spec = serde_json::from_value::<FlowSpec>(json!({
            "region": "heteronet-global",
            "max_participants": 100,
            "max_rooms": DEFAULT_FLOW_MAX_ROOMS,
            "rate_limit": {
                "requests_per_second": 75,
                "burst": 150
            },
            "metadata": {}
        }));
        assert_eq!(
            spec.ok().map(|spec| spec.rate_limit),
            Some(FlowRateLimit {
                requests_per_second: 75,
                burst: 150,
            })
        );
    }

    #[test]
    fn flow_spec_rejects_removed_traffic_mode() {
        let spec = serde_json::from_value::<FlowSpec>(json!({
            "region": "heteronet-global",
            "traffic_mode": "forwarded",
            "max_participants": 100,
            "max_rooms": DEFAULT_FLOW_MAX_ROOMS,
            "rate_limit": {
                "requests_per_second": DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND,
                "burst": DEFAULT_FLOW_RATE_LIMIT_BURST
            },
            "metadata": {}
        }));
        assert!(spec.is_err());
    }

    #[test]
    fn flow_spec_rejects_removed_turn_mode() {
        let spec = serde_json::from_value::<FlowSpec>(json!({
            "region": "heteronet-global",
            "max_participants": 100,
            "max_rooms": DEFAULT_FLOW_MAX_ROOMS,
            "rate_limit": {
                "requests_per_second": DEFAULT_FLOW_RATE_LIMIT_REQUESTS_PER_SECOND,
                "burst": DEFAULT_FLOW_RATE_LIMIT_BURST
            },
            "turn_enabled": true,
            "metadata": {}
        }));
        assert!(spec.is_err());
    }

    #[test]
    fn syouyu_bucket_contract_is_strict() -> Result<(), Box<dyn std::error::Error>> {
        let spec = SyouyuSpec {
            region: "heteronet-global".into(),
            bucket_name: "game-builds-2026".into(),
            quota_bytes: 10 * 1_024 * 1_024 * 1_024,
            quota_objects: 1_000_000,
            metadata: json!({}),
        };
        spec.validate()?;

        let mut unknown = serde_json::to_value(spec)?;
        unknown["public"] = json!(true);
        assert!(serde_json::from_value::<SyouyuSpec>(unknown).is_err());
        Ok(())
    }

    #[test]
    fn syouyu_rejects_invalid_bucket_names() {
        for name in ["ab", ".hidden", "trailing.", "UPPER", "192.0.2.1"] {
            let spec = SyouyuSpec {
                region: "heteronet-global".into(),
                bucket_name: name.into(),
                quota_bytes: 1_048_576,
                quota_objects: 1,
                metadata: json!({}),
            };
            assert!(spec.validate().is_err(), "{name} must be rejected");
        }
    }

    #[test]
    fn syouyu_rejects_regions_without_a_storage_cluster() {
        let spec = SyouyuSpec {
            region: "heteronet-jp".into(),
            bucket_name: "game-builds-2026".into(),
            quota_bytes: 1_048_576,
            quota_objects: 1,
            metadata: json!({}),
        };
        assert!(spec.validate().is_err());
    }

    #[test]
    fn resource_quota_defaults_missing_syouyu_for_rolling_upgrades()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut value = serde_json::to_value(ResourceQuotaLimits::default())?;
        value
            .as_object_mut()
            .ok_or("resource quota must be an object")?
            .remove("syouyu");
        let decoded = serde_json::from_value::<ResourceQuotaLimits>(value)?;
        assert_eq!(decoded.syouyu, super::SyouyuQuotaLimits::default());
        Ok(())
    }

    #[test]
    fn resource_quota_defaults_new_runtime_limits_for_rolling_upgrades()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut value = serde_json::to_value(ResourceQuotaLimits::default())?;
        let flash = value
            .get_mut("flash")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("flash quota must be an object")?;
        flash.remove("max_weekly_cpu_millicore_seconds");
        flash.remove("max_weekly_memory_mib_seconds");
        let decoded = serde_json::from_value::<ResourceQuotaLimits>(value)?;
        assert_eq!(
            decoded.flash.max_weekly_cpu_millicore_seconds,
            super::DEFAULT_FLASH_WEEKLY_CPU_MILLICORE_SECONDS
        );
        assert_eq!(
            decoded.flash.max_weekly_memory_mib_seconds,
            super::DEFAULT_FLASH_WEEKLY_MEMORY_MIB_SECONDS
        );
        Ok(())
    }

    #[test]
    fn syouyu_resource_quota_defaults_limit_each_tenant() {
        let limits = super::SyouyuQuotaLimits::default();

        assert_eq!(limits.max_buckets, 10);
        assert_eq!(limits.max_bytes_per_bucket, 10 * 1_024 * 1_024 * 1_024);
        assert_eq!(limits.max_total_bytes, 30 * 1_024 * 1_024 * 1_024);
        assert_eq!(
            ResourceQuotaLimits::default().flash.max_weekly_gpu_seconds,
            40_320
        );
        assert_eq!(
            ResourceQuotaLimits::default()
                .flash
                .max_weekly_cpu_millicore_seconds,
            3_245_760_000
        );
        assert_eq!(
            ResourceQuotaLimits::default()
                .flash
                .max_weekly_memory_mib_seconds,
            2_836_280_317
        );
    }

    fn flash_spec() -> FlashSpec {
        FlashSpec {
            stopped: false,
            ssh_enabled: None,
            region: "heteronet-global".into(),
            image: "ghcr.io/example/game-server:v1".into(),
            task_role: None,
            replicas: 3,
            autoscaling: None,
            cpu_millis: 500,
            memory_mib: 512,
            gpu_type: None,
            ephemeral_storage_gib: 10,
            rootfs_storage_gib: None,
            persistent_storage_gib: None,
            deployment: None,
            restore_from_backup_id: None,
            ports: vec![FlashPort {
                name: "game-udp".into(),
                protocol: FlashProtocol::Udp,
                container_port: 7777,
                service_port: MIN_FLASH_SERVICE_PORT,
            }],
            exposure: FlashExposure {
                authentication: None,
                exposure_type: FlashExposureType::Public,
                traffic_mode: FlashTrafficMode::Direct,
                endpoint_mode: super::FlashEndpointMode::Ip,
                allowed_source_cidrs: vec!["192.0.2.10".into(), "2001:db8::/48".into()],
                denied_source_cidrs: vec!["192.0.2.128/25".into()],
            },
            egress: FlashEgress::default(),
            public_peers: None,
            network: None,
            env: [("LOG_LEVEL".into(), "info".into())].into_iter().collect(),
            secret_files: Default::default(),
            secret_env: Default::default(),
            command: vec!["/app/server".into()],
            args: vec!["--port=7777".into()],
            metadata: [("team".into(), json!("simulation"))].into_iter().collect(),
        }
    }

    #[test]
    fn flash_secret_environment_names_are_validated_and_legacy_files_migrate()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut spec = flash_spec();
        spec.secret_env
            .insert("DATABASE_URL".into(), "database-url".into());
        spec.validate_request()?;
        assert_eq!(spec.effective_secret_env()?["DATABASE_URL"], "database-url");

        spec.env.insert("DATABASE_URL".into(), "plain-text".into());
        assert!(spec.validate_request().is_err());
        spec.env.remove("DATABASE_URL");
        spec.secret_env.insert("BAD-NAME".into(), "api-key".into());
        assert!(spec.validate_request().is_err());
        spec.secret_env.remove("BAD-NAME");

        spec.secret_files.insert("api-key".into(), "api-key".into());
        spec.validate_request()?;
        assert_eq!(spec.effective_secret_env()?["API_KEY"], "api-key");
        Ok(())
    }

    #[test]
    fn flash_autoscaling_validation_and_roundtrip() -> Result<(), Box<dyn std::error::Error>> {
        let fixed = serde_json::to_value(flash_spec())?;
        assert!(fixed.get("autoscaling").is_none());
        assert!(fixed["exposure"].get("endpoint_mode").is_none());
        let decoded: FlashSpec = serde_json::from_value(fixed.clone())?;
        assert_eq!(decoded.reserved_replicas(), 3);
        assert_eq!(serde_json::to_value(decoded)?, fixed);

        for targets in [
            json!({"target_cpu_utilization_percent": 1}),
            json!({"target_memory_utilization_percent": 100}),
            json!({"target_cpu_utilization_percent": 70, "target_memory_utilization_percent": 80}),
        ] {
            let mut value = fixed.clone();
            value["autoscaling"] = targets;
            value["autoscaling"]["min_replicas"] = json!(3);
            value["autoscaling"]["max_replicas"] = json!(6);
            let spec: FlashSpec = serde_json::from_value(value.clone())?;
            spec.validate_request()?;
            spec.validate()?;
            assert_eq!(spec.reserved_replicas(), 6);
            assert_eq!(serde_json::to_value(spec)?, value);
        }
        for scaling in [
            json!({"min_replicas": 1, "max_replicas": 6}),
            json!({"min_replicas": 0, "max_replicas": 6, "target_cpu_utilization_percent": 70}),
            json!({"min_replicas": 4, "max_replicas": 3, "target_cpu_utilization_percent": 70}),
            json!({"min_replicas": 4, "max_replicas": 6, "target_cpu_utilization_percent": 70}),
            json!({"min_replicas": 1, "max_replicas": 2, "target_cpu_utilization_percent": 70}),
            json!({"min_replicas": 1, "max_replicas": 6, "target_cpu_utilization_percent": 0}),
            json!({"min_replicas": 1, "max_replicas": 6, "target_memory_utilization_percent": 101}),
            json!({"min_replicas": 1, "max_replicas": 6, "target_cpu_utilization_percent": 70, "target_memory_utilization_percent": 0}),
        ] {
            let mut value = fixed.clone();
            value["autoscaling"] = scaling;
            let spec: FlashSpec = serde_json::from_value(value)?;
            assert!(spec.validate_request().is_err());
            assert!(spec.validate().is_err());
        }
        let mut web = fixed.clone();
        web["exposure"]["type"] = json!("public");
        web["exposure"]["traffic_mode"] = json!("forwarded");
        web["exposure"]["endpoint_mode"] = json!("web");
        web["exposure"]["allowed_source_cidrs"] = json!([]);
        web["exposure"]["denied_source_cidrs"] = json!([]);
        web["ports"][0]["protocol"] = json!("tcp");
        web["autoscaling"] = json!({
            "min_replicas": 0, "max_replicas": 6,
            "target_cpu_utilization_percent": 70
        });
        let web: FlashSpec = serde_json::from_value(web)?;
        web.validate_request()?;
        web.validate()?;
        assert_eq!(
            web.autoscaling.ok_or("autoscaling")?.idle_timeout_seconds,
            super::DEFAULT_FLASH_IDLE_TIMEOUT_SECONDS
        );
        let mut unknown = fixed;
        unknown["autoscaling"] = json!({"min_replicas": 1, "max_replicas": 6, "target_cpu_utilization_percent": 70, "unknown": true});
        assert!(serde_json::from_value::<FlashSpec>(unknown).is_err());
        Ok(())
    }

    #[test]
    fn flash_endpoint_mode_validation() -> Result<(), Box<dyn std::error::Error>> {
        for exposure in ["public", "internal"] {
            for traffic in ["forwarded", "direct"] {
                for mode in ["ip", "load_balancer", "web"] {
                    let mut value = serde_json::to_value(flash_spec())?;
                    value["exposure"]["type"] = json!(exposure);
                    value["exposure"]["traffic_mode"] = json!(traffic);
                    value["exposure"]["endpoint_mode"] = json!(mode);
                    if mode == "web" {
                        value["ports"][0]["protocol"] = json!("tcp");
                        value["exposure"]["allowed_source_cidrs"] = json!([]);
                        value["exposure"]["denied_source_cidrs"] = json!([]);
                    }
                    let spec: FlashSpec = serde_json::from_value(value)?;
                    let valid = if mode != "ip" {
                        exposure == "public" && traffic == "forwarded"
                    } else {
                        exposure == "public" || traffic == "forwarded"
                    };
                    assert_eq!(spec.validate_request().is_ok(), valid);
                    assert_eq!(spec.validate().is_ok(), valid);
                    if mode != "ip" {
                        assert_eq!(
                            serde_json::to_value(spec)?["exposure"]["endpoint_mode"],
                            mode
                        );
                    }
                }
            }
        }
        let mut unknown = serde_json::to_value(flash_spec())?;
        unknown["exposure"]["endpoint_mode"] = json!("unknown");
        assert!(serde_json::from_value::<FlashSpec>(unknown).is_err());
        Ok(())
    }

    #[test]
    fn flash_web_requires_single_tcp_port_and_rejects_source_acls()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut spec = flash_spec();
        spec.exposure.endpoint_mode = super::FlashEndpointMode::Web;
        spec.exposure.traffic_mode = FlashTrafficMode::Forwarded;
        spec.exposure.allowed_source_cidrs.clear();
        spec.exposure.denied_source_cidrs.clear();
        spec.ports[0].protocol = FlashProtocol::Tcp;
        spec.validate_request()?;
        spec.validate()?;
        let serialized = serde_json::to_value(&spec)?;
        assert_eq!(serialized["exposure"]["endpoint_mode"], "web");
        assert_eq!(serde_json::from_value::<FlashSpec>(serialized)?, spec);

        for ports in [
            vec![],
            vec![FlashPort {
                protocol: FlashProtocol::Udp,
                ..spec.ports[0].clone()
            }],
            vec![
                spec.ports[0].clone(),
                FlashPort {
                    name: "second".into(),
                    service_port: MIN_FLASH_SERVICE_PORT + 1,
                    ..spec.ports[0].clone()
                },
            ],
        ] {
            let mut invalid = spec.clone();
            invalid.ports = ports;
            assert!(invalid.validate_request().is_err());
            assert!(invalid.validate().is_err());
        }
        for (allow, deny) in [
            (vec!["0.0.0.0/0".into()], vec![]),
            (vec![], vec!["192.0.2.0/24".into()]),
            (vec!["::/0".into()], vec!["2001:db8::/32".into()]),
        ] {
            let mut invalid = spec.clone();
            invalid.exposure.allowed_source_cidrs = allow;
            invalid.exposure.denied_source_cidrs = deny;
            assert!(invalid.validate_request().is_err());
            assert!(invalid.validate().is_err());
            for mode in [
                super::FlashEndpointMode::Ip,
                super::FlashEndpointMode::LoadBalancer,
            ] {
                invalid.exposure.endpoint_mode = mode;
                invalid.validate_request()?;
                invalid.validate()?;
            }
        }
        spec.autoscaling = Some(super::FlashAutoscaling {
            min_replicas: 1,
            max_replicas: 6,
            target_cpu_utilization_percent: Some(70),
            target_memory_utilization_percent: None,
            idle_timeout_seconds: super::DEFAULT_FLASH_IDLE_TIMEOUT_SECONDS,
        });
        spec.validate_request()?;
        spec.validate()?;
        assert_eq!(spec.reserved_replicas(), 6);
        Ok(())
    }

    #[test]
    fn flash_spec_json_contract_is_exact_and_strict() -> Result<(), Box<dyn std::error::Error>> {
        let spec = flash_spec();
        spec.validate()?;
        let value = serde_json::to_value(&spec)?;
        assert_eq!(value["ports"][0]["protocol"], json!("udp"));
        assert_eq!(value["exposure"]["type"], json!("public"));
        assert_eq!(value["exposure"]["traffic_mode"], json!("direct"));
        assert_eq!(
            value["exposure"]["allowed_source_cidrs"],
            json!(["192.0.2.10", "2001:db8::/48"])
        );
        assert_eq!(
            value["exposure"]["denied_source_cidrs"],
            json!(["192.0.2.128/25"])
        );
        assert_eq!(value["ephemeral_storage_gib"], json!(10));
        assert!(value.get("gpu_type").is_none());
        assert_eq!(value["egress"]["mode"], json!("internet"));
        assert_eq!(value["egress"]["allow_same_organization"], json!(false));

        let mut unknown = value;
        unknown["runtime_class"] = json!("runc");
        assert!(serde_json::from_value::<FlashSpec>(unknown).is_err());
        Ok(())
    }

    #[test]
    fn flash_spec_defaults_and_bounds_ephemeral_storage() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut value = serde_json::to_value(flash_spec())?;
        value
            .as_object_mut()
            .ok_or("Flash spec must be an object")?
            .remove("ephemeral_storage_gib");
        value["exposure"]
            .as_object_mut()
            .ok_or("Flash exposure must be an object")?
            .remove("allowed_source_cidrs");
        value["exposure"]
            .as_object_mut()
            .ok_or("Flash exposure must be an object")?
            .remove("denied_source_cidrs");
        value
            .as_object_mut()
            .ok_or("Flash spec must be an object")?
            .remove("egress");
        let defaulted = serde_json::from_value::<FlashSpec>(value)?;
        assert_eq!(defaulted.ephemeral_storage_gib, 10);
        assert_eq!(defaulted.rootfs_storage_gib, None);
        assert_eq!(defaulted.persistent_storage_gib, None);
        assert!(defaulted.exposure.allowed_source_cidrs.is_empty());
        assert!(defaulted.exposure.denied_source_cidrs.is_empty());
        assert_eq!(defaulted.egress.mode, FlashEgressMode::Internet);
        assert!(!defaulted.egress.allow_same_organization);
        assert_eq!(defaulted.gpu_type, None);

        let mut gpu = flash_spec();
        gpu.replicas = 1;
        gpu.gpu_type = Some("nvidia-geforce-gtx-1080-ti".into());
        gpu.validate()?;
        assert_eq!(
            serde_json::to_value(&gpu)?["gpu_type"],
            json!("nvidia-geforce-gtx-1080-ti")
        );

        let mut invalid_gpu = flash_spec();
        invalid_gpu.replicas = 1;
        invalid_gpu.gpu_type = Some("NVIDIA-GeForce-GTX-1080-Ti".into());
        assert!(invalid_gpu.validate().is_err());

        let mut replicated_gpu = flash_spec();
        replicated_gpu.gpu_type = Some("nvidia-geforce-gtx-1080-ti".into());
        assert!(replicated_gpu.validate().is_err());

        let mut autoscaled_gpu = flash_spec();
        autoscaled_gpu.replicas = 1;
        autoscaled_gpu.gpu_type = Some("nvidia-geforce-gtx-1080-ti".into());
        autoscaled_gpu.autoscaling = Some(super::FlashAutoscaling {
            min_replicas: 1,
            max_replicas: 2,
            target_cpu_utilization_percent: Some(70),
            target_memory_utilization_percent: None,
            idle_timeout_seconds: super::DEFAULT_FLASH_IDLE_TIMEOUT_SECONDS,
        });
        assert!(autoscaled_gpu.validate().is_err());

        let mut owner_authorized = flash_spec();
        owner_authorized.ephemeral_storage_gib = 20;
        owner_authorized.validate()?;

        let mut oversized = flash_spec();
        oversized.ephemeral_storage_gib = MAX_FLASH_EPHEMERAL_STORAGE_GIB + 1;
        assert!(oversized.validate().is_err());
        let mut split = flash_spec();
        split.ephemeral_storage_gib = 30;
        split.rootfs_storage_gib = Some(20);
        assert!(split.validate().is_ok());
        split.rootfs_storage_gib = Some(30);
        assert!(split.validate().is_err());
        split.rootfs_storage_gib = Some(3);
        split.persistent_storage_gib = Some(26);
        assert!(split.validate().is_ok());
        split.persistent_storage_gib = Some(27);
        assert!(split.validate().is_err());
        split.persistent_storage_gib = Some(0);
        assert!(split.validate().is_err());
        Ok(())
    }

    #[test]
    fn flash_gpu_type_is_a_strict_dns_label() {
        assert!(super::valid_flash_gpu_type("a"));
        assert!(super::valid_flash_gpu_type("nvidia-geforce-gtx-1080-ti"));
        assert!(super::valid_flash_gpu_type(&"a".repeat(63)));

        for invalid in [
            "",
            "-nvidia",
            "nvidia-",
            "NVIDIA",
            "nvidia_t4",
            "nvidia.t4",
            "nvidia/t4",
            "nvidiá",
        ] {
            assert!(!super::valid_flash_gpu_type(invalid), "{invalid}");
        }
        assert!(!super::valid_flash_gpu_type(&"a".repeat(64)));
    }

    #[test]
    fn resource_quota_allows_owner_configured_flash_limits() -> Result<(), DomainError> {
        let mut limits = ResourceQuotaLimits::default();
        limits.flash.max_disk_gib_per_vm = 20;
        limits.flash.max_total_disk_gib = 200;

        limits.validate()
    }

    #[test]
    fn flash_request_allows_server_assigned_service_port() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut value = serde_json::to_value(flash_spec())?;
        value["ports"][0]
            .as_object_mut()
            .ok_or("port must be an object")?
            .remove("service_port");
        let spec = serde_json::from_value::<FlashSpec>(value)?;
        spec.validate_request()?;
        assert!(spec.validate().is_err());
        Ok(())
    }

    #[test]
    fn flash_spec_allows_no_endpoints() -> Result<(), Box<dyn std::error::Error>> {
        let mut spec = flash_spec();
        spec.ports.clear();
        spec.validate()?;
        spec.validate_request()?;
        Ok(())
    }

    #[test]
    fn flash_spec_rejects_unsafe_or_ambiguous_workloads() -> Result<(), Box<dyn std::error::Error>>
    {
        let mut spec = flash_spec();
        spec.ports.push(spec.ports[0].clone());
        assert!(spec.validate().is_err());

        let mut spec = flash_spec();
        spec.image = "invalid image".into();
        assert!(spec.validate().is_err());

        let mut spec = flash_spec();
        spec.env.insert("INVALID-NAME".into(), "value".into());
        assert!(spec.validate().is_err());

        let mut spec = flash_spec();
        spec.exposure.exposure_type = FlashExposureType::Internal;
        spec.exposure.traffic_mode = FlashTrafficMode::Direct;
        assert!(spec.validate().is_err());

        let mut value = serde_json::to_value(flash_spec())?;
        value["metadata"] = json!([]);
        assert!(serde_json::from_value::<FlashSpec>(value).is_err());

        let mut spec = flash_spec();
        spec.exposure.allowed_source_cidrs = vec!["not-an-ip".into()];
        assert!(spec.validate().is_err());

        let mut spec = flash_spec();
        spec.exposure.denied_source_cidrs = vec!["192.0.2.1".into(), "192.0.2.1/32".into()];
        assert!(spec.validate().is_err());

        let mut spec = flash_spec();
        spec.egress.mode = FlashEgressMode::Restricted;
        spec.egress.allowed_destination_cidrs = vec!["10.250.0.0/16".into()];
        assert!(spec.validate().is_err());
        Ok(())
    }

    #[test]
    fn supports_middle_wildcards() {
        let document = PolicyDocument {
            version: POLICY_VERSION.into(),
            statements: vec![PolicyStatement {
                effect: PolicyEffect::Allow,
                sid: None,
                actions: vec!["project:*:read".into()],
                not_actions: vec![],
                resources: vec!["hc:org:*".into()],
                not_resources: vec![],
                conditions: Default::default(),
            }],
        };

        assert!(document.validate().is_ok());
    }
}
