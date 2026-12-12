mod cloud_organizations;
mod flash_backup_destinations;
mod flash_backups;
mod flash_billing;
mod flash_capacity_waits;
mod flash_operations;
mod flash_placement;
mod flash_ssh_keys;
mod iam_groups;
mod iam_roles;
mod identity_center;
pub use cloud_organizations::{
    CloudAccount, CloudOrganization, CloudOrganizationTree, CloudOrganizationalUnit,
    CloudScpAttachment, CloudServiceControlPolicy,
};
mod organizations;
pub use flash_capacity_waits::{
    FlashCapacityClaim, FlashCapacityOutcome, FlashCapacityWait, FlashCapacityWaitOptions,
    FlashCapacityWaitState, flash_start_is_ready,
};
pub use flash_operations::{
    BackupPolicyInput, FlashBackupPolicy, FlashEvent, FlashRevision, rollback_spec,
};
pub use flash_placement::FlashPlacementInput;
pub use iam_groups::{IamGroup, IamPermissionsBoundary};
pub use iam_roles::{
    BrowserRoleSession, IamRole, IamRoleSession, IamRoleSessionInfo, NewIamRoleSession,
};
pub use identity_center::{
    IdentityCenterAssignment, IdentityCenterGroup, IdentityCenterPermissionSet,
    IdentityCenterSession, IdentityCenterUser,
};
pub use organizations::{OrganizationMemberQuota, UnassignedQuotaResource};
mod flash_domains;
mod workload_identity;
pub use flash_backup_destinations::{FlashBackupDestination, NewFlashBackupDestination};
pub use flash_backups::FlashBackup;
pub use flash_billing::{FlashRateCard, FlashWeeklyBudget, NewFlashRateCard, NewFlashWeeklyBudget};
pub use flash_domains::FlashDomainBinding;
pub use flash_ssh_keys::FlashSshKey;
pub use workload_identity::WorkloadTokenPrincipal;

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use heterocloud_domain::{
    FlashExposureType, FlashProtocol, FlashSpec, FlowSpec, IamPolicy, MAX_FLASH_SERVICE_PORT,
    MIN_FLASH_SERVICE_PORT, Organization, OrganizationId, PolicyDocument, PolicyId, Principal,
    PrincipalId, PrincipalKind, Project, ProjectId, ResourceQuotaLimits, ServiceInstance,
    ServiceInstanceId, ServiceState, SyouyuSpec, User, UserId, UserStatus, VpcPeer, VpcSpec,
    valid_flash_gpu_type,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{PgPool, Postgres, QueryBuilder, Transaction, postgres::PgPoolOptions};
use thiserror::Error;
use uuid::Uuid;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

pub const MAX_REALTIME_METRIC_HISTORY_SAMPLES: i64 = 240;
pub const MAX_FLOW_ACCESS_CONTEXT_RECORDS_PER_SERVICE: i64 = 100;
pub const MAX_FLOW_ACCESS_CONTEXT_LIST_SIZE: i64 = MAX_FLOW_ACCESS_CONTEXT_RECORDS_PER_SERVICE;
pub const MAX_FLOW_DEVELOPER_CREDENTIALS_PER_SERVICE: i64 = 100;
pub const MAX_FLOW_DEVELOPER_CREDENTIAL_LIST_SIZE: i64 = 100;
pub const MAX_USER_LOGIN_EVENTS_PER_USER: i64 = 100;
pub const MAX_GPU_PRIVATE_ASSIGNMENTS: usize = 10_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVisibility {
    #[default]
    Open,
    Private,
}

impl GpuVisibility {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Private => "private",
        }
    }
}

impl TryFrom<&str> for GpuVisibility {
    type Error = StoreError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "open" => Ok(Self::Open),
            "private" => Ok(Self::Private),
            _ => Err(StoreError::Invariant("unknown GPU visibility")),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct GpuDeviceRecord {
    pub id: Uuid,
    pub management_id: String,
    pub gpu_type: String,
    pub display_name: String,
    pub visibility: GpuVisibility,
    pub available: bool,
    pub assigned_user_ids: Vec<Uuid>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

struct GpuDeviceConfig<'a> {
    pub management_id: &'a str,
    pub gpu_type: &'a str,
    pub display_name: &'a str,
    pub visibility: GpuVisibility,
    pub assigned_user_ids: &'a [Uuid],
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GpuCatalogDevice {
    pub management_id: String,
    pub gpu_type: String,
    pub display_name: String,
    #[serde(default)]
    pub visibility: GpuVisibility,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub assigned_user_ids: Vec<Uuid>,
}

#[derive(Clone, Debug, Serialize)]
pub struct GpuTypeAvailability {
    pub gpu_type: String,
    pub display_name: String,
    pub access: GpuVisibility,
    pub total: u32,
    pub available: u32,
}

#[derive(Clone)]
pub struct Store {
    pool: PgPool,
}

impl Store {
    pub async fn connect(database_url: &str, max_connections: u32) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new()
            .max_connections(max_connections)
            .min_connections(1)
            .connect(database_url)
            .await?;
        Ok(Self { pool })
    }

    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub async fn migrate(&self) -> Result<(), StoreError> {
        // Migration 38 was staged in the preceding compatibility release.
        // Do not raise this ceiling until every process recognizes the new version.
        // SQLx's migrator can return while its session advisory lock is still
        // held (for example on a checksum mismatch). Never return that session
        // to the pool, including if the caller is cancelled during migration.
        let mut connection = self.pool.acquire().await?;
        connection.close_on_drop();
        let result = MIGRATOR.run_to(38, &mut *connection).await;
        let closed = connection.close().await;
        result?;
        closed?;
        Ok(())
    }

    pub async fn ping(&self) -> Result<(), StoreError> {
        sqlx::query("SELECT 1").execute(&self.pool).await?;
        Ok(())
    }

    pub async fn list_gpu_devices(&self) -> Result<Vec<GpuDeviceRecord>, StoreError> {
        let rows = sqlx::query_as::<_, GpuDeviceRow>(
            "SELECT d.id, d.management_id, d.gpu_type, d.display_name, d.visibility,
                    d.available,
                    COALESCE(
                        array_agg(a.user_id ORDER BY a.user_id)
                            FILTER (WHERE a.user_id IS NOT NULL),
                        '{}'::uuid[]
                    ) AS assigned_user_ids,
                    d.created_at, d.updated_at
             FROM gpu_devices d
             LEFT JOIN gpu_device_user_assignments a ON a.gpu_device_id = d.id
             GROUP BY d.id
             ORDER BY lower(d.display_name), d.gpu_type, d.management_id, d.id",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(GpuDeviceRecord::try_from).collect()
    }

    pub async fn gpu_device(&self, id: Uuid) -> Result<Option<GpuDeviceRecord>, StoreError> {
        sqlx::query_as::<_, GpuDeviceRow>(
            "SELECT d.id, d.management_id, d.gpu_type, d.display_name, d.visibility,
                    d.available,
                    COALESCE(
                        array_agg(a.user_id ORDER BY a.user_id)
                            FILTER (WHERE a.user_id IS NOT NULL),
                        '{}'::uuid[]
                    ) AS assigned_user_ids,
                    d.created_at, d.updated_at
             FROM gpu_devices d
             LEFT JOIN gpu_device_user_assignments a ON a.gpu_device_id = d.id
             WHERE d.id = $1
             GROUP BY d.id",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?
        .map(GpuDeviceRecord::try_from)
        .transpose()
    }

    pub async fn list_accessible_gpu_types(
        &self,
        user_id: Option<UserId>,
    ) -> Result<Vec<GpuTypeAvailability>, StoreError> {
        let rows = sqlx::query_as::<_, GpuTypeAvailabilityRow>(
            "SELECT d.gpu_type,
                    min(d.display_name) AS display_name,
                    CASE WHEN bool_or(d.visibility = 'open')
                         THEN 'open' ELSE 'private' END AS access,
                    count(*)::bigint AS total,
                    count(*) FILTER (WHERE d.available)::bigint AS available
             FROM gpu_devices d
             WHERE d.visibility = 'open'
                OR ($1::uuid IS NOT NULL AND EXISTS (
                    SELECT 1 FROM gpu_device_user_assignments a
                    WHERE a.gpu_device_id = d.id AND a.user_id = $1
                ))
             GROUP BY d.gpu_type
             ORDER BY lower(min(d.display_name)), d.gpu_type",
        )
        .bind(user_id.map(|id| id.0))
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(GpuTypeAvailability::try_from)
            .collect()
    }

    pub async fn sync_gpu_catalog(
        &self,
        devices: &[GpuCatalogDevice],
    ) -> Result<Vec<GpuDeviceRecord>, StoreError> {
        const MAX_GPU_CATALOG_DEVICES: usize = 4096;
        if devices.len() > MAX_GPU_CATALOG_DEVICES {
            return Err(StoreError::RequestRejected(format!(
                "GPU catalog contains more than {MAX_GPU_CATALOG_DEVICES} devices"
            )));
        }
        let mut devices = devices.to_vec();
        let mut management_ids = BTreeSet::new();
        let mut display_names = BTreeMap::new();
        for device in &devices {
            if !management_ids.insert(device.management_id.as_str()) {
                return Err(StoreError::RequestRejected(
                    "GPU catalog management_id values must be unique".into(),
                ));
            }
            if let Some(existing) = display_names.insert(&device.gpu_type, &device.display_name)
                && existing != &device.display_name
            {
                return Err(StoreError::RequestRejected(
                    "all devices of one gpu_type must use the same display_name".into(),
                ));
            }
        }
        drop(management_ids);
        drop(display_names);

        let mut transaction = self.pool.begin().await?;
        lock_flash_allocations(&mut transaction).await?;
        let assigned_user_ids = devices
            .iter()
            .flat_map(|device| device.assigned_user_ids.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let active_user_ids = if assigned_user_ids.is_empty() {
            BTreeSet::new()
        } else {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM users
                 WHERE id = ANY($1) AND status = 'active'
                 ORDER BY id
                 FOR KEY SHARE",
            )
            .bind(&assigned_user_ids)
            .fetch_all(&mut *transaction)
            .await?
            .into_iter()
            .collect::<BTreeSet<_>>()
        };
        for device in &mut devices {
            device
                .assigned_user_ids
                .retain(|user_id| active_user_ids.contains(user_id));
            device.assigned_user_ids.sort_unstable();
            device.assigned_user_ids.dedup();
        }
        sqlx::query("SELECT id FROM gpu_devices ORDER BY id FOR UPDATE")
            .fetch_all(&mut *transaction)
            .await?;
        let old_rows = sqlx::query_as::<_, GpuCatalogSnapshotRow>(
            "SELECT d.management_id, d.gpu_type, d.display_name, d.visibility,
                    COALESCE(
                        array_agg(a.user_id ORDER BY a.user_id)
                            FILTER (WHERE a.user_id IS NOT NULL),
                        '{}'::uuid[]
                    ) AS assigned_user_ids
             FROM gpu_devices d
             LEFT JOIN gpu_device_user_assignments a ON a.gpu_device_id = d.id
             GROUP BY d.id",
        )
        .fetch_all(&mut *transaction)
        .await?;
        let old_by_management_id = old_rows
            .into_iter()
            .map(|row| (row.management_id.clone(), row))
            .collect::<BTreeMap<_, _>>();
        let incoming_by_management_id = devices
            .iter()
            .map(|device| (device.management_id.as_str(), device))
            .collect::<BTreeMap<_, _>>();
        let mut affected_types = BTreeSet::new();
        for (management_id, old) in &old_by_management_id {
            let incoming = incoming_by_management_id
                .get(management_id.as_str())
                .copied();
            match incoming {
                None => {
                    affected_types.insert(old.gpu_type.clone());
                }
                Some(device)
                    if old.gpu_type != device.gpu_type
                        || old.display_name != device.display_name
                        || old.visibility != device.visibility.as_str()
                        || old.assigned_user_ids != {
                            let mut ids = device.assigned_user_ids.clone();
                            ids.sort_unstable();
                            ids
                        } =>
                {
                    affected_types.insert(old.gpu_type.clone());
                    affected_types.insert(device.gpu_type.clone());
                }
                Some(_) => {}
            }
        }
        for device in &devices {
            if !old_by_management_id.contains_key(&device.management_id) {
                affected_types.insert(device.gpu_type.clone());
            }
        }
        let incoming_ids = devices
            .iter()
            .map(|device| device.management_id.clone())
            .collect::<Vec<_>>();
        sqlx::query(
            "DELETE FROM gpu_devices
             WHERE cardinality($1::text[]) = 0 OR management_id <> ALL($1)",
        )
        .bind(&incoming_ids)
        .execute(&mut *transaction)
        .await?;
        for device in &devices {
            let config = GpuDeviceConfig {
                management_id: &device.management_id,
                gpu_type: &device.gpu_type,
                display_name: &device.display_name,
                visibility: device.visibility,
                assigned_user_ids: &device.assigned_user_ids,
            };
            validate_gpu_device_config_fields(&mut transaction, &config).await?;
            let id = sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO gpu_devices
                    (id, management_id, gpu_type, display_name, visibility, available)
                 VALUES ($1, $2, $3, $4, $5, $6)
                 ON CONFLICT (management_id) DO UPDATE
                 SET gpu_type = EXCLUDED.gpu_type,
                     display_name = EXCLUDED.display_name,
                     visibility = EXCLUDED.visibility,
                     available = EXCLUDED.available,
                     updated_at = CASE
                         WHEN (gpu_devices.gpu_type, gpu_devices.display_name,
                               gpu_devices.visibility, gpu_devices.available)
                              IS DISTINCT FROM
                              (EXCLUDED.gpu_type, EXCLUDED.display_name,
                               EXCLUDED.visibility, EXCLUDED.available)
                         THEN now() ELSE gpu_devices.updated_at END
                 RETURNING id",
            )
            .bind(Uuid::now_v7())
            .bind(&device.management_id)
            .bind(&device.gpu_type)
            .bind(&device.display_name)
            .bind(device.visibility.as_str())
            .bind(device.available)
            .fetch_one(&mut *transaction)
            .await?;
            replace_gpu_device_assignments(&mut transaction, id, &device.assigned_user_ids).await?;
        }
        enqueue_flash_gpu_reconciles(&mut transaction, &affected_types).await?;
        transaction.commit().await?;
        self.list_gpu_devices().await
    }

    pub async fn validate_gpu_access_update(
        &self,
        visibility: GpuVisibility,
        assigned_user_ids: &[Uuid],
    ) -> Result<(), StoreError> {
        if visibility == GpuVisibility::Open && !assigned_user_ids.is_empty() {
            return Err(StoreError::RequestRejected(
                "open GPUs cannot have private user assignments".into(),
            ));
        }
        if assigned_user_ids.len() > MAX_GPU_PRIVATE_ASSIGNMENTS {
            return Err(StoreError::RequestRejected(format!(
                "a GPU can have at most {MAX_GPU_PRIVATE_ASSIGNMENTS} private user assignments"
            )));
        }
        let user_ids = assigned_user_ids.iter().copied().collect::<BTreeSet<_>>();
        if user_ids.len() != assigned_user_ids.len() {
            return Err(StoreError::RequestRejected(
                "assigned_user_ids must not contain duplicates".into(),
            ));
        }
        if !user_ids.is_empty() {
            let user_ids = user_ids.into_iter().collect::<Vec<_>>();
            let active_users = sqlx::query_scalar::<_, i64>(
                "SELECT count(*) FROM users WHERE id = ANY($1) AND status = 'active'",
            )
            .bind(&user_ids)
            .fetch_one(&self.pool)
            .await?;
            if usize::try_from(active_users).ok() != Some(user_ids.len()) {
                return Err(StoreError::RequestRejected(
                    "assigned_user_ids must reference active users".into(),
                ));
            }
        }
        Ok(())
    }

    pub async fn principal_user_id(
        &self,
        principal_id: PrincipalId,
    ) -> Result<Option<UserId>, StoreError> {
        Ok(sqlx::query_scalar::<_, Uuid>(
            "SELECT p.user_id FROM principals p
             JOIN users u ON u.id = p.user_id AND u.status = 'active'
             WHERE p.id = $1 AND p.enabled = true AND p.user_id IS NOT NULL",
        )
        .bind(principal_id.0)
        .fetch_optional(&self.pool)
        .await?
        .map(UserId))
    }

    pub async fn list_owner_accounts(&self) -> Result<Vec<OwnerAccountRecord>, StoreError> {
        let rows = sqlx::query_as::<_, OwnerAccountRow>(
            "SELECT u.id, u.email, u.display_name, u.status, u.created_at,
                    (u.password_hash IS NOT NULL) AS has_local_password,
                    COALESCE(identities.items, '[]'::jsonb) AS external_identities,
                    COALESCE(memberships.items, '[]'::jsonb) AS memberships,
                    latest.id AS last_login_id,
                    host(latest.source_ip) AS last_login_ip,
                    latest.authentication_method AS last_login_authentication_method,
                    latest.occurred_at AS last_login_occurred_at,
                    COALESCE(logins.login_count, 0) AS login_count
             FROM users u
             LEFT JOIN LATERAL (
                 SELECT jsonb_agg(
                     jsonb_build_object(
                         'issuer', i.issuer,
                         'subject', i.subject,
                         'created_at', i.created_at
                     ) ORDER BY i.created_at, i.issuer
                 ) AS items
                 FROM user_external_identities i
                 WHERE i.user_id = u.id
             ) identities ON true
             LEFT JOIN LATERAL (
                 SELECT jsonb_agg(
                     jsonb_build_object(
                         'organization_id', m.organization_id,
                         'organization_slug', o.slug,
                         'organization_name', o.name,
                         'principal_id', m.principal_id,
                         'role', m.role
                     ) ORDER BY o.name, o.id
                 ) AS items
                 FROM organization_memberships m
                 JOIN organizations o ON o.id = m.organization_id
                 WHERE m.user_id = u.id
             ) memberships ON true
             LEFT JOIN LATERAL (
                 SELECT l.id, l.source_ip, l.authentication_method, l.occurred_at
                 FROM user_login_events l
                 WHERE l.user_id = u.id
                 ORDER BY l.occurred_at DESC, l.id DESC
                 LIMIT 1
             ) latest ON true
             LEFT JOIN LATERAL (
                 SELECT count(*) AS login_count
                 FROM user_login_events l
                 WHERE l.user_id = u.id
             ) logins ON true
             ORDER BY u.created_at DESC, u.id DESC",
        )
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter().map(owner_account_from_row).collect()
    }

    pub async fn list_user_login_events(
        &self,
        user_id: UserId,
        limit: i64,
    ) -> Result<Vec<UserLoginEventRecord>, StoreError> {
        let limit = limit.clamp(1, MAX_USER_LOGIN_EVENTS_PER_USER);
        let events = sqlx::query_as::<_, UserLoginEventRecord>(
            "SELECT id, user_id, host(source_ip) AS source_ip,
                    authentication_method, occurred_at
             FROM user_login_events
             WHERE user_id = $1
             ORDER BY occurred_at DESC, id DESC
             LIMIT $2",
        )
        .bind(user_id.0)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(events)
    }

    pub async fn resource_quota_defaults(&self) -> Result<ResourceQuotaLimits, StoreError> {
        let limits = sqlx::query_scalar::<_, Value>(
            "SELECT limits FROM resource_quota_defaults WHERE singleton = true",
        )
        .fetch_one(&self.pool)
        .await?;
        parse_resource_quota(limits)
    }

    pub async fn organization_service_quotas_enabled(&self) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT organization_service_quotas_enabled FROM cloud_security_activation WHERE singleton = true",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn organization_flash_weekly_quotas_enabled(&self) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT organization_flash_weekly_quotas_enabled FROM cloud_security_activation WHERE singleton = true",
        ).fetch_one(&self.pool).await?)
    }

    pub async fn organization_registry_credentials_enabled(&self) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT organization_registry_credentials_enabled FROM cloud_security_activation WHERE singleton = true",
        ).fetch_one(&self.pool).await?)
    }

    /// After every API replica is upgraded, serialize activation against all
    /// in-flight allocation transactions so the limit has a clear boundary.
    pub async fn enable_organization_registry_credentials(&self) -> Result<(), StoreError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('heterocloud-quota-defaults', 0))",
        )
        .execute(&mut *transaction)
        .await?;
        let updated = sqlx::query("UPDATE cloud_security_activation SET organization_registry_credentials_enabled = true WHERE singleton = true")
            .execute(&mut *transaction).await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Invariant(
                "missing cloud security activation row",
            ));
        }
        transaction.commit().await?;
        Ok(())
    }

    pub async fn iam_conditions_enabled(&self) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT iam_conditions_enabled FROM cloud_security_activation WHERE singleton = true",
        )
        .fetch_one(&self.pool)
        .await?)
    }

    /// Enable only after the provider CRD, all provider instances and all
    /// workers have been upgraded. The flag and refresh requests commit as a
    /// single transaction so an interrupted rollout can be retried safely.
    pub async fn enable_organization_flash_weekly_quotas(&self) -> Result<u64, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let updated = sqlx::query("UPDATE cloud_security_activation SET organization_flash_weekly_quotas_enabled = true WHERE singleton = true")
            .execute(&mut *transaction).await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::Invariant(
                "missing cloud security activation row",
            ));
        }
        let count = self
            .enqueue_flash_quota_reconcile_tx(&mut transaction, None)
            .await?;
        transaction.commit().await?;
        Ok(count)
    }

    /// Provider policy for metering across all accounts. Disabled until every
    /// Flash API/controller understands the new policy and CRD fields.
    pub async fn cloud_flash_weekly_quota(
        &self,
        account: OrganizationId,
    ) -> Result<Option<(Vec<OrganizationId>, ResourceQuotaLimits)>, StoreError> {
        let (cloud_id, enabled, value) = sqlx::query_as::<_, (Uuid, bool, Value)>(
            "SELECT c.id, a.organization_flash_weekly_quotas_enabled, COALESCE(q.limits,d.limits)
             FROM cloud_organization_accounts ca JOIN cloud_organizations c ON c.id=ca.organization_id
             CROSS JOIN cloud_security_activation a CROSS JOIN resource_quota_defaults d
             LEFT JOIN organization_resource_quotas q ON q.organization_id=c.management_account_id
             WHERE ca.account_id=$1 AND a.singleton AND d.singleton",
        )
        .bind(account.0)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::NotFound)?;
        if !enabled {
            return Ok(None);
        }
        let accounts: Vec<Uuid> = sqlx::query_scalar(
            "SELECT account_id FROM cloud_organization_accounts WHERE organization_id=$1 ORDER BY account_id LIMIT 10001",
        ).bind(cloud_id).fetch_all(&self.pool).await?;
        if accounts.is_empty() || accounts.len() > 10_000 {
            return Err(StoreError::Invariant(
                "invalid cloud organization account count",
            ));
        }
        Ok(Some((
            accounts.into_iter().map(OrganizationId).collect(),
            parse_resource_quota(value)?,
        )))
    }

    pub async fn effective_resource_quota(
        &self,
        organization_id: OrganizationId,
    ) -> Result<ResourceQuotaLimits, StoreError> {
        let limits = sqlx::query_scalar::<_, Value>(
            "SELECT COALESCE(q.limits, d.limits)
             FROM organizations o
             CROSS JOIN resource_quota_defaults d
             LEFT JOIN organization_resource_quotas q ON q.organization_id = o.id
             WHERE o.id = $1 AND d.singleton = true",
        )
        .bind(organization_id.0)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::NotFound)?;
        parse_resource_quota(limits)
    }

    pub async fn update_resource_quota_defaults(
        &self,
        limits: &ResourceQuotaLimits,
    ) -> Result<ResourceQuotaLimits, StoreError> {
        validate_resource_quota(limits)?;
        let value = serde_json::to_value(limits)?;
        let mut transaction = self.pool.begin().await?;
        // All allocation transactions take this lock in shared mode before
        // the organization and account locks, preventing a default change
        // from racing a cross-account admission decision.
        sqlx::query(
            "SELECT pg_advisory_xact_lock(hashtextextended('heterocloud-quota-defaults', 0))",
        )
        .execute(&mut *transaction)
        .await?;
        let stored = sqlx::query_scalar::<_, Value>(
            "UPDATE resource_quota_defaults
             SET limits = $1, updated_at = now()
             WHERE singleton = true
             RETURNING limits",
        )
        .bind(value)
        .fetch_one(&mut *transaction)
        .await?;
        self.enqueue_flash_quota_reconcile_tx(&mut transaction, None)
            .await?;
        transaction.commit().await?;
        parse_resource_quota(stored)
    }

    pub async fn set_organization_resource_quota(
        &self,
        organization_id: OrganizationId,
        limits: &ResourceQuotaLimits,
    ) -> Result<ResourceQuotaLimits, StoreError> {
        validate_resource_quota(limits)?;
        let value = serde_json::to_value(limits)?;
        let mut transaction = self.pool.begin().await?;
        lock_tenant_allocations(&mut transaction, organization_id).await?;
        let stored = sqlx::query_scalar::<_, Value>(
            "INSERT INTO organization_resource_quotas (organization_id, limits)
             SELECT id, $2 FROM organizations WHERE id = $1
             ON CONFLICT (organization_id) DO UPDATE
             SET limits = EXCLUDED.limits, updated_at = now()
             RETURNING limits",
        )
        .bind(organization_id.0)
        .bind(value)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::NotFound)?;
        self.enqueue_organization_flash_quotas_tx(&mut transaction, organization_id)
            .await?;
        transaction.commit().await?;
        parse_resource_quota(stored)
    }

    pub async fn clear_organization_resource_quota(
        &self,
        organization_id: OrganizationId,
    ) -> Result<ResourceQuotaLimits, StoreError> {
        let mut transaction = self.pool.begin().await?;
        lock_tenant_allocations(&mut transaction, organization_id).await?;
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM organizations WHERE id = $1)",
        )
        .bind(organization_id.0)
        .fetch_one(&mut *transaction)
        .await?;
        if !exists {
            return Err(StoreError::NotFound);
        }
        sqlx::query("DELETE FROM organization_resource_quotas WHERE organization_id = $1")
            .bind(organization_id.0)
            .execute(&mut *transaction)
            .await?;
        let limits = resource_quota_in_transaction(&mut transaction, organization_id).await?;
        self.enqueue_organization_flash_quotas_tx(&mut transaction, organization_id)
            .await?;
        transaction.commit().await?;
        Ok(limits)
    }

    pub async fn enqueue_flash_quota_reconcile(
        &self,
        organization_id: Option<OrganizationId>,
    ) -> Result<u64, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let count = self
            .enqueue_flash_quota_reconcile_tx(&mut transaction, organization_id)
            .await?;
        transaction.commit().await?;
        Ok(count)
    }

    async fn enqueue_organization_flash_quotas_tx(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        account: OrganizationId,
    ) -> Result<(), StoreError> {
        let accounts: Vec<Uuid> = sqlx::query_scalar(
            "SELECT a.account_id FROM cloud_organization_accounts a
             JOIN cloud_organizations c ON c.id=a.organization_id
             WHERE c.management_account_id=$1 ORDER BY a.account_id",
        )
        .bind(account.0)
        .fetch_all(&mut **transaction)
        .await?;
        if accounts.is_empty() {
            self.enqueue_flash_quota_reconcile_tx(transaction, Some(account))
                .await?;
        } else {
            for id in accounts {
                self.enqueue_flash_quota_reconcile_tx(transaction, Some(OrganizationId(id)))
                    .await?;
            }
        }
        Ok(())
    }

    async fn enqueue_flash_quota_reconcile_tx(
        &self,
        transaction: &mut Transaction<'_, Postgres>,
        organization_id: Option<OrganizationId>,
    ) -> Result<u64, StoreError> {
        let rows = sqlx::query_as::<_, FlashQuotaReconcileRow>(
            "SELECT s.id, s.organization_id, s.project_id, s.generation,
                    principal.id AS principal_id
             FROM service_instances s
             JOIN LATERAL (
                 SELECT p.id
                 FROM principals p
                 WHERE p.organization_id = s.organization_id AND p.enabled = true
                 ORDER BY (p.id::text = (
                   SELECT e.payload->>'principal_id' FROM outbox_events e
                   WHERE e.aggregate_id = s.id AND e.topic = 'service-instance.reconcile'
                     AND e.payload->>'generation' = s.generation::text
                   ORDER BY e.created_at DESC, e.id DESC LIMIT 1
                 )) DESC NULLS LAST, p.id
                 LIMIT 1
             ) principal ON true
             WHERE s.provider = 'flash' AND s.state <> 'deleting'
               AND ($1::uuid IS NULL OR s.organization_id = $1)
             ORDER BY s.id",
        )
        .bind(organization_id.map(|id| id.0))
        .fetch_all(&mut **transaction)
        .await?;
        for row in &rows {
            sqlx::query(
                "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
                 VALUES ($1, 'service-instance.flash-quota', $2, $3)",
            )
            .bind(Uuid::now_v7())
            .bind(row.id)
            .bind(serde_json::json!({
                "service_instance_id": ServiceInstanceId(row.id),
                "organization_id": OrganizationId(row.organization_id),
                "project_id": ProjectId(row.project_id),
                "principal_id": PrincipalId(row.principal_id),
                "provider": "flash",
                "generation": row.generation,
            }))
            .execute(&mut **transaction)
            .await?;
        }
        u64::try_from(rows.len()).map_err(|_| StoreError::Invariant("too many Flash services"))
    }

    pub async fn list_resource_quota_tenants(
        &self,
    ) -> Result<Vec<ResourceQuotaTenant>, StoreError> {
        let defaults = self.resource_quota_defaults().await?;
        let rows = sqlx::query_as::<_, ResourceQuotaTenantRow>(
            "SELECT o.id, o.slug, o.name, o.created_at, q.limits AS override_limits,
                    c.id AS cloud_organization_id, c.name AS cloud_organization_name,
                    c.management_account_id
             FROM organizations o
             LEFT JOIN organization_resource_quotas q ON q.organization_id = o.id
             JOIN cloud_organization_accounts a ON a.account_id = o.id
             JOIN cloud_organizations c ON c.id = a.organization_id
             ORDER BY lower(o.name), o.id",
        )
        .fetch_all(&self.pool)
        .await?;
        let allocations = sqlx::query_as::<_, TenantServiceAllocationRow>(
            "SELECT organization_id, provider, spec
             FROM service_instances
             WHERE provider IN ('flow', 'flash', 'syouyu')",
        )
        .fetch_all(&self.pool)
        .await?;
        let flow_credentials = sqlx::query_as::<_, TenantCredentialUsageRow>(
            "SELECT c.organization_id, count(*) AS active_credentials
             FROM flow_developer_credentials c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.revoked_at IS NULL
               AND c.expires_at > now()
               AND s.provider = 'flow'
               AND s.state <> 'deleting'
             GROUP BY c.organization_id, c.service_instance_id",
        )
        .fetch_all(&self.pool)
        .await?;
        let registry_credentials = sqlx::query_as::<_, TenantCredentialUsageRow>(
            "SELECT organization_id, count(*) AS active_credentials
             FROM registry_credentials
             WHERE status IN ('provisioning', 'active')
             GROUP BY organization_id",
        )
        .fetch_all(&self.pool)
        .await?;

        let mut usage_by_organization = BTreeMap::<Uuid, ResourceQuotaUsage>::new();
        for allocation in allocations {
            let usage = usage_by_organization
                .entry(allocation.organization_id)
                .or_default();
            match allocation.provider.as_str() {
                "flow" => {
                    let spec: FlowSpec = serde_json::from_value(allocation.spec)?;
                    usage.add_flow_spec(&spec);
                }
                "flash" => {
                    let spec: FlashSpec = serde_json::from_value(allocation.spec)?;
                    usage.add_flash_spec(&spec);
                }
                "syouyu" => {
                    let spec: SyouyuSpec = serde_json::from_value(allocation.spec)?;
                    usage.add_syouyu_spec(&spec);
                }
                _ => return Err(StoreError::Invariant("unknown quota provider")),
            }
        }
        for row in flow_credentials {
            let count = u64::try_from(row.active_credentials)
                .map_err(|_| StoreError::Invariant("negative Flow credential count"))?;
            let usage = usage_by_organization
                .entry(row.organization_id)
                .or_default();
            usage.flow_developer_credentials =
                usage.flow_developer_credentials.saturating_add(count);
            usage.flow_max_developer_credentials_per_service =
                usage.flow_max_developer_credentials_per_service.max(count);
        }
        for row in registry_credentials {
            let count = u64::try_from(row.active_credentials)
                .map_err(|_| StoreError::Invariant("negative Registry credential count"))?;
            usage_by_organization
                .entry(row.organization_id)
                .or_default()
                .registry_credentials = count;
        }

        rows.into_iter()
            .map(|row| {
                let override_limits = row.override_limits.map(parse_resource_quota).transpose()?;
                let effective_limits = override_limits.clone().unwrap_or_else(|| defaults.clone());
                let usage = usage_by_organization.remove(&row.id).unwrap_or_default();
                Ok(ResourceQuotaTenant {
                    organization: Organization {
                        id: OrganizationId(row.id),
                        slug: row.slug,
                        name: row.name,
                        created_at: row.created_at,
                    },
                    cloud_organization_id: row.cloud_organization_id,
                    cloud_organization_name: row.cloud_organization_name,
                    management_account_id: row.management_account_id,
                    override_limits,
                    effective_limits,
                    usage,
                })
            })
            .collect()
    }

    pub async fn bootstrap_admin(
        &self,
        input: BootstrapAdmin<'_>,
    ) -> Result<SessionUser, StoreError> {
        let mut transaction = self.pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heterocloud-bootstrap', 0))")
            .execute(&mut *transaction)
            .await?;
        if let Some(user) = lookup_user_by_email(&mut transaction, input.email).await? {
            transaction.commit().await?;
            return self
                .session_user(user.id)
                .await?
                .ok_or(StoreError::Invariant(
                    "bootstrap user exists without an organization membership",
                ));
        }

        let user_id = UserId::new();
        let organization_id = OrganizationId::new();
        let principal_id = PrincipalId::new();
        sqlx::query(
            "INSERT INTO users (id, email, display_name, password_hash, status)
             VALUES ($1, lower($2), $3, $4, 'active')",
        )
        .bind(user_id.0)
        .bind(input.email)
        .bind(input.display_name)
        .bind(input.password_hash)
        .execute(&mut *transaction)
        .await?;
        sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ($1, $2, $3)")
            .bind(organization_id.0)
            .bind(input.organization_slug)
            .bind(input.organization_name)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "INSERT INTO principals
                (id, organization_id, kind, name, user_id, quota_user_id, enabled)
             VALUES ($1, $2, 'user', $3, $4, $4, true)",
        )
        .bind(principal_id.0)
        .bind(organization_id.0)
        .bind(input.display_name)
        .bind(user_id.0)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO organization_memberships
                (organization_id, user_id, principal_id, role)
             VALUES ($1, $2, $3, 'owner')",
        )
        .bind(organization_id.0)
        .bind(user_id.0)
        .bind(principal_id.0)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;

        self.session_user(user_id)
            .await?
            .ok_or(StoreError::Invariant(
                "bootstrap transaction did not produce a session user",
            ))
    }

    pub async fn password_user_by_email(
        &self,
        email: &str,
    ) -> Result<Option<PasswordUser>, StoreError> {
        let row = sqlx::query_as::<_, UserRow>(
            "SELECT id, email, display_name, password_hash, status, created_at
             FROM users
             WHERE lower(email) = lower($1) AND password_hash IS NOT NULL",
        )
        .bind(email)
        .fetch_optional(&self.pool)
        .await?;
        row.map(PasswordUser::try_from).transpose()
    }

    pub async fn create_session(
        &self,
        user_id: UserId,
        token_hash: &[u8; 32],
        expires_at: DateTime<Utc>,
        source_ip: Option<&str>,
        authentication_method: &str,
    ) -> Result<Uuid, StoreError> {
        if !matches!(authentication_method, "local" | "oidc") {
            return Err(StoreError::RequestRejected(
                "unsupported authentication method".to_owned(),
            ));
        }
        let id = Uuid::now_v7();
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO sessions (id, user_id, token_hash, expires_at)
             VALUES ($1, $2, $3, $4)",
        )
        .bind(id)
        .bind(user_id.0)
        .bind(token_hash.as_slice())
        .bind(expires_at)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO user_login_events
                (user_id, session_id, source_ip, authentication_method)
             VALUES ($1, $2, $3::inet, $4)",
        )
        .bind(user_id.0)
        .bind(id)
        .bind(source_ip)
        .bind(authentication_method)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "DELETE FROM user_login_events
             WHERE user_id = $1
               AND id NOT IN (
                   SELECT id
                   FROM user_login_events
                   WHERE user_id = $1
                   ORDER BY occurred_at DESC, id DESC
                   LIMIT $2
               )",
        )
        .bind(user_id.0)
        .bind(MAX_USER_LOGIN_EVENTS_PER_USER)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(id)
    }

    pub async fn create_invitation(
        &self,
        organization_id: OrganizationId,
        created_by: UserId,
        code_hash: &[u8; 32],
        expires_at: DateTime<Utc>,
    ) -> Result<Uuid, StoreError> {
        let id = Uuid::now_v7();
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM cli_device_authorizations WHERE expires_at <= now()")
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "DELETE FROM cli_access_tokens
             WHERE expires_at <= now() - interval '7 days'
                OR revoked_at <= now() - interval '7 days'",
        )
        .execute(&mut *transaction)
        .await?;
        let result = sqlx::query(
            "INSERT INTO invitations
                (id, code_hash, created_by, organization_id, max_uses, expires_at)
             SELECT $1, $2, $3, m.organization_id, 1, $5
             FROM organization_memberships m
             WHERE m.organization_id = $4 AND m.user_id = $3 AND m.role IN ('owner', 'admin')",
        )
        .bind(id)
        .bind(code_hash.as_slice())
        .bind(created_by.0)
        .bind(organization_id.0)
        .bind(expires_at)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            transaction.rollback().await?;
            return Err(StoreError::NotFound);
        }
        transaction.commit().await?;
        Ok(id)
    }

    pub async fn invitation_available(&self, code_hash: &[u8; 32]) -> Result<bool, StoreError> {
        sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM invitations
                 WHERE code_hash = $1
                   AND revoked_at IS NULL
                   AND expires_at > now()
                   AND max_uses = 1
                   AND used_count = 0
             )",
        )
        .bind(code_hash.as_slice())
        .fetch_one(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Accept an invitation using an existing authenticated account. Locking
    /// the invitation makes registration and joining mutually exclusive.
    pub async fn join_organization_with_invitation(
        &self,
        user_id: UserId,
        code_hash: &[u8; 32],
    ) -> Result<Organization, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let (invitation_id, organization_id) = sqlx::query_as::<_, (Uuid, Uuid)>(
            "SELECT id, organization_id FROM invitations
             WHERE code_hash = $1 AND organization_id IS NOT NULL
               AND revoked_at IS NULL AND expires_at > now()
               AND max_uses = 1 AND used_count = 0 FOR UPDATE",
        )
        .bind(code_hash.as_slice())
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::InvitationUnavailable)?;
        let active = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM users WHERE id = $1 AND status = 'active')",
        )
        .bind(user_id.0)
        .fetch_one(&mut *transaction)
        .await?;
        if !active {
            return Err(StoreError::NotFound);
        }
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM organization_memberships
             WHERE organization_id = $1 AND user_id = $2)",
        )
        .bind(organization_id)
        .bind(user_id.0)
        .fetch_one(&mut *transaction)
        .await?;
        if exists {
            return Err(StoreError::Conflict);
        }
        let principal_id = PrincipalId::new();
        sqlx::query(
            "INSERT INTO principals (id, organization_id, kind, name, user_id, quota_user_id)
             VALUES ($1, $2, 'user', $3, $4, $4)",
        )
        .bind(principal_id.0)
        .bind(organization_id)
        .bind(format!("user-{}", user_id.0.simple()))
        .bind(user_id.0)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO organization_memberships (organization_id, user_id, principal_id, role)
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(organization_id)
        .bind(user_id.0)
        .bind(principal_id.0)
        .execute(&mut *transaction)
        .await?;
        sqlx::query("UPDATE invitations SET used_count = 1 WHERE id = $1")
            .bind(invitation_id)
            .execute(&mut *transaction)
            .await?;
        let organization = sqlx::query_as::<_, OrganizationRow>(
            "SELECT id, slug, name, created_at FROM organizations WHERE id = $1",
        )
        .bind(organization_id)
        .fetch_one(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Organization::try_from(organization)
    }

    pub async fn register_with_invitation(
        &self,
        input: RegisterWithInvitation<'_>,
    ) -> Result<SessionUser, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let invitation = sqlx::query_as::<_, (Uuid, Option<Uuid>)>(
            "SELECT id, organization_id
             FROM invitations
             WHERE code_hash = $1
               AND revoked_at IS NULL
               AND expires_at > now()
               AND max_uses = 1
               AND used_count = 0
             FOR UPDATE",
        )
        .bind(input.code_hash.as_slice())
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::InvitationUnavailable)?;
        let organization_id = invitation.1.ok_or(StoreError::InvitationUnavailable)?;
        let consumed = sqlx::query(
            "UPDATE invitations
             SET used_count = 1
             WHERE id = $1
               AND revoked_at IS NULL
               AND expires_at > now()
               AND max_uses = 1
               AND used_count = 0",
        )
        .bind(invitation.0)
        .execute(&mut *transaction)
        .await?;
        if consumed.rows_affected() != 1 {
            return Err(StoreError::InvitationUnavailable);
        }
        if lookup_user_by_email(&mut transaction, input.email)
            .await?
            .is_some()
        {
            return Err(StoreError::AlreadyExists);
        }

        let user_id = UserId::new();
        let principal_id = PrincipalId::new();
        sqlx::query(
            "INSERT INTO users (id, email, display_name, password_hash, status)
             VALUES ($1, lower($2), $3, $4, 'active')",
        )
        .bind(user_id.0)
        .bind(input.email)
        .bind(input.display_name)
        .bind(input.password_hash)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO principals
                (id, organization_id, kind, name, user_id, quota_user_id, enabled)
             VALUES ($1, $2, 'user', $3, $4, $4, true)",
        )
        .bind(principal_id.0)
        .bind(organization_id)
        .bind(input.display_name)
        .bind(user_id.0)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO organization_memberships
                (organization_id, user_id, principal_id, role)
             VALUES ($1, $2, $3, 'member')",
        )
        .bind(organization_id)
        .bind(user_id.0)
        .bind(principal_id.0)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        self.session_user(user_id)
            .await?
            .ok_or(StoreError::Invariant(
                "registration transaction did not produce a session user",
            ))
    }

    pub async fn find_or_create_oidc_user(
        &self,
        input: OidcUser<'_>,
    ) -> Result<SessionUser, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let lock_key = format!(
            "heterocloud-oidc:{}:{}:{}",
            input.issuer.len(),
            input.issuer,
            input.subject
        );
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(lock_key)
            .execute(&mut *transaction)
            .await?;

        let existing_user_id = sqlx::query_scalar::<_, Uuid>(
            "SELECT user_id
             FROM user_external_identities
             WHERE issuer = $1 AND subject = $2",
        )
        .bind(input.issuer)
        .bind(input.subject)
        .fetch_optional(&mut *transaction)
        .await?;
        if let Some(user_id) = existing_user_id {
            transaction.commit().await?;
            return self
                .session_user(UserId(user_id))
                .await?
                .ok_or(StoreError::Invariant(
                    "OIDC identity exists without a complete user membership",
                ));
        }

        if lookup_user_by_email(&mut transaction, input.email)
            .await?
            .is_some()
        {
            return Err(StoreError::AlreadyExists);
        }

        let user_id = UserId::new();
        let organization_id = OrganizationId::new();
        let principal_id = PrincipalId::new();
        let organization_slug = format!("user-{}", user_id.0.simple());
        sqlx::query(
            "INSERT INTO users (id, email, display_name, password_hash, status)
             VALUES ($1, lower($2), $3, NULL, 'active')",
        )
        .bind(user_id.0)
        .bind(input.email)
        .bind(input.display_name)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO user_external_identities (issuer, subject, user_id)
             VALUES ($1, $2, $3)",
        )
        .bind(input.issuer)
        .bind(input.subject)
        .bind(user_id.0)
        .execute(&mut *transaction)
        .await?;
        sqlx::query("INSERT INTO organizations (id, slug, name) VALUES ($1, $2, $3)")
            .bind(organization_id.0)
            .bind(organization_slug)
            .bind(input.display_name)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "INSERT INTO principals
                (id, organization_id, kind, name, user_id, quota_user_id, enabled)
             VALUES ($1, $2, 'user', $3, $4, $4, true)",
        )
        .bind(principal_id.0)
        .bind(organization_id.0)
        .bind(input.display_name)
        .bind(user_id.0)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO organization_memberships
                (organization_id, user_id, principal_id, role)
             VALUES ($1, $2, $3, 'owner')",
        )
        .bind(organization_id.0)
        .bind(user_id.0)
        .bind(principal_id.0)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;

        self.session_user(user_id)
            .await?
            .ok_or(StoreError::Invariant(
                "OIDC registration transaction did not produce a session user",
            ))
    }

    pub async fn session_user_by_token_hash(
        &self,
        token_hash: &[u8; 32],
    ) -> Result<Option<SessionUser>, StoreError> {
        let user_id = sqlx::query_scalar::<_, Uuid>(
            "UPDATE sessions s
             SET last_seen_at = now()
             FROM users u
             WHERE s.token_hash = $1 AND s.expires_at > now()
               AND u.id = s.user_id AND u.status = 'active'
             RETURNING s.user_id",
        )
        .bind(token_hash.as_slice())
        .fetch_optional(&self.pool)
        .await?;
        match user_id {
            Some(id) => self.session_user(UserId(id)).await,
            None => Ok(None),
        }
    }

    pub async fn delete_session(&self, token_hash: &[u8; 32]) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = $1")
            .bind(token_hash.as_slice())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn create_cli_device_authorization(
        &self,
        device_code_hash: &[u8; 32],
        user_code_hash: &[u8; 32],
        organization_id: OrganizationId,
        interval_seconds: i32,
        expires_at: DateTime<Utc>,
    ) -> Result<Uuid, StoreError> {
        let id = Uuid::now_v7();
        let mut transaction = self.pool.begin().await?;
        sqlx::query("DELETE FROM cli_device_authorizations WHERE expires_at <= now()")
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "DELETE FROM cli_access_tokens
             WHERE expires_at <= now() - interval '7 days'
                OR revoked_at <= now() - interval '7 days'",
        )
        .execute(&mut *transaction)
        .await?;
        let result = sqlx::query(
            "INSERT INTO cli_device_authorizations
                (id, device_code_hash, user_code_hash, organization_id,
                 interval_seconds, expires_at)
             SELECT $1, $2, $3, o.id, $5, $6
             FROM organizations o
             WHERE o.id = $4",
        )
        .bind(id)
        .bind(device_code_hash.as_slice())
        .bind(user_code_hash.as_slice())
        .bind(organization_id.0)
        .bind(interval_seconds)
        .bind(expires_at)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            transaction.rollback().await?;
            return Err(StoreError::NotFound);
        }
        transaction.commit().await?;
        Ok(id)
    }

    pub async fn cli_device_authorization_by_user_code(
        &self,
        user_code_hash: &[u8; 32],
    ) -> Result<Option<CliDeviceAuthorization>, StoreError> {
        sqlx::query_as::<_, CliDeviceAuthorizationRow>(
            "SELECT d.id, d.organization_id, o.slug AS organization_slug,
                    o.name AS organization_name, d.status, d.expires_at
             FROM cli_device_authorizations d
             JOIN organizations o ON o.id = d.organization_id
             WHERE d.user_code_hash = $1",
        )
        .bind(user_code_hash.as_slice())
        .fetch_optional(&self.pool)
        .await?
        .map(CliDeviceAuthorization::try_from)
        .transpose()
    }

    pub async fn approve_cli_device_authorization(
        &self,
        user_code_hash: &[u8; 32],
        user_id: UserId,
    ) -> Result<CliDeviceApprovalOutcome, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let row = sqlx::query_as::<_, (Uuid, Uuid, String, DateTime<Utc>)>(
            "SELECT id, organization_id, status, expires_at
             FROM cli_device_authorizations
             WHERE user_code_hash = $1
             FOR UPDATE",
        )
        .bind(user_code_hash.as_slice())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some((id, organization_id, status, expires_at)) = row else {
            transaction.rollback().await?;
            return Ok(CliDeviceApprovalOutcome::NotFound);
        };
        if expires_at <= Utc::now() {
            transaction.rollback().await?;
            return Ok(CliDeviceApprovalOutcome::Expired);
        }
        if status != "pending" {
            transaction.rollback().await?;
            return Ok(CliDeviceApprovalOutcome::InvalidState);
        }
        let is_member = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM organization_memberships
                 WHERE organization_id = $1 AND user_id = $2
             )",
        )
        .bind(organization_id)
        .bind(user_id.0)
        .fetch_one(&mut *transaction)
        .await?;
        if !is_member {
            transaction.rollback().await?;
            return Ok(CliDeviceApprovalOutcome::Forbidden);
        }
        sqlx::query(
            "UPDATE cli_device_authorizations
             SET status = 'approved', approved_user_id = $2, approved_at = now()
             WHERE id = $1",
        )
        .bind(id)
        .bind(user_id.0)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(CliDeviceApprovalOutcome::Approved)
    }

    pub async fn exchange_cli_device_authorization(
        &self,
        device_code_hash: &[u8; 32],
        access_token_prefix: &str,
        access_token_hash: &[u8; 32],
        access_token_expires_at: DateTime<Utc>,
    ) -> Result<CliDeviceExchangeOutcome, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let row = sqlx::query_as::<_, CliDeviceExchangeRow>(
            "SELECT id, organization_id, approved_user_id, status,
                    interval_seconds, expires_at, last_polled_at
             FROM cli_device_authorizations
             WHERE device_code_hash = $1
             FOR UPDATE",
        )
        .bind(device_code_hash.as_slice())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(row) = row else {
            transaction.rollback().await?;
            return Ok(CliDeviceExchangeOutcome::InvalidDeviceCode);
        };
        let now = Utc::now();
        if row.expires_at <= now {
            transaction.rollback().await?;
            return Ok(CliDeviceExchangeOutcome::Expired);
        }
        if row.status == "denied" {
            transaction.rollback().await?;
            return Ok(CliDeviceExchangeOutcome::Denied);
        }
        if row.status == "consumed" {
            transaction.rollback().await?;
            return Ok(CliDeviceExchangeOutcome::InvalidDeviceCode);
        }
        if row.last_polled_at.is_some_and(|last| {
            last + chrono::Duration::seconds(i64::from(row.interval_seconds)) > now
        }) {
            transaction.rollback().await?;
            return Ok(CliDeviceExchangeOutcome::SlowDown);
        }
        sqlx::query("UPDATE cli_device_authorizations SET last_polled_at = $2 WHERE id = $1")
            .bind(row.id)
            .bind(now)
            .execute(&mut *transaction)
            .await?;
        if row.status == "pending" {
            transaction.commit().await?;
            return Ok(CliDeviceExchangeOutcome::Pending);
        }
        if row.status != "approved" {
            transaction.rollback().await?;
            return Err(StoreError::Invariant(
                "unknown CLI device authorization state",
            ));
        }
        let user_id = row.approved_user_id.ok_or(StoreError::Invariant(
            "approved CLI device authorization has no user",
        ))?;
        let still_a_member = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (
                 SELECT 1 FROM organization_memberships
                 WHERE organization_id = $1 AND user_id = $2
             )",
        )
        .bind(row.organization_id)
        .bind(user_id)
        .fetch_one(&mut *transaction)
        .await?;
        if !still_a_member {
            transaction.rollback().await?;
            return Ok(CliDeviceExchangeOutcome::Denied);
        }
        let token_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO cli_access_tokens
                (id, user_id, organization_id, prefix, token_hash, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(token_id)
        .bind(user_id)
        .bind(row.organization_id)
        .bind(access_token_prefix)
        .bind(access_token_hash.as_slice())
        .bind(access_token_expires_at)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "UPDATE cli_device_authorizations
             SET status = 'consumed', consumed_at = now()
             WHERE id = $1",
        )
        .bind(row.id)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(CliDeviceExchangeOutcome::Issued {
            token_id,
            user_id: UserId(user_id),
            organization_id: OrganizationId(row.organization_id),
            expires_at: access_token_expires_at,
        })
    }

    pub async fn authenticate_cli_access_token(
        &self,
        prefix: &str,
        token_hash: &[u8; 32],
    ) -> Result<Option<CliAccessTokenPrincipal>, StoreError> {
        let row = sqlx::query_as::<_, CliAccessTokenRow>(
            "UPDATE cli_access_tokens t
             SET last_used_at = now()
             FROM users u, organization_memberships m, principals p
             WHERE t.prefix = $1 AND t.token_hash = $2
               AND t.revoked_at IS NULL AND t.expires_at > now()
               AND u.id = t.user_id AND u.status = 'active'
               AND m.user_id = t.user_id AND m.organization_id = t.organization_id
               AND p.id = m.principal_id AND p.organization_id = m.organization_id
               AND p.user_id = m.user_id AND p.enabled = true
             RETURNING t.id, t.user_id, t.organization_id, t.expires_at",
        )
        .bind(prefix)
        .bind(token_hash.as_slice())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let user = self
            .session_user(UserId(row.user_id))
            .await?
            .ok_or(StoreError::Invariant("CLI token refers to a missing user"))?;
        Ok(Some(CliAccessTokenPrincipal {
            token_id: row.id,
            user,
            organization_id: OrganizationId(row.organization_id),
            expires_at: row.expires_at,
        }))
    }

    pub async fn revoke_cli_access_token(&self, token_id: Uuid) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE cli_access_tokens SET revoked_at = now()
             WHERE id = $1 AND revoked_at IS NULL",
        )
        .bind(token_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn session_user(&self, user_id: UserId) -> Result<Option<SessionUser>, StoreError> {
        let user = sqlx::query_as::<_, UserRow>(
            "SELECT id, email, display_name, password_hash, status, created_at
             FROM users WHERE id = $1",
        )
        .bind(user_id.0)
        .fetch_optional(&self.pool)
        .await?
        .map(user_from_row)
        .transpose()?;
        let Some(user) = user else {
            return Ok(None);
        };
        let memberships = sqlx::query_as::<_, MembershipRow>(
            "SELECT m.organization_id, m.principal_id, m.role,
                    o.slug AS organization_slug, o.name AS organization_name
             FROM organization_memberships m
             JOIN organizations o ON o.id = m.organization_id
             JOIN principals p ON p.id = m.principal_id AND p.organization_id = m.organization_id
                              AND p.user_id = m.user_id AND p.enabled = true
             WHERE m.user_id = $1
             ORDER BY o.name, o.id",
        )
        .bind(user_id.0)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(Membership::try_from)
        .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(SessionUser { user, memberships }))
    }

    /// A display name belongs to the human user, not to their IAM principal.
    /// Keeping principal names unchanged preserves account-scoped IAM identity.
    pub async fn rename_user(&self, user_id: UserId, name: &str) -> Result<(), StoreError> {
        let updated = sqlx::query(
            "UPDATE users SET display_name = $2, updated_at = now() WHERE id = $1 AND status = 'active'",
        )
        .bind(user_id.0)
        .bind(name)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub async fn authorization_context(
        &self,
        user_id: UserId,
        organization_id: OrganizationId,
    ) -> Result<Option<AuthorizationContext>, StoreError> {
        let membership = sqlx::query_as::<_, MembershipAuthRow>(
            "SELECT m.principal_id, m.role
             FROM organization_memberships m
             JOIN principals p ON p.id = m.principal_id AND p.organization_id = m.organization_id
                              AND p.user_id = m.user_id AND p.enabled = true
             JOIN users u ON u.id = m.user_id AND u.status = 'active'
             WHERE m.user_id = $1 AND m.organization_id = $2",
        )
        .bind(user_id.0)
        .bind(organization_id.0)
        .fetch_optional(&self.pool)
        .await?;
        let Some(membership) = membership else {
            return Ok(None);
        };
        let policies = sqlx::query_scalar::<_, Value>(
            "SELECT p.document FROM iam_policies p
             WHERE p.organization_id = $1 AND (
                EXISTS (SELECT 1 FROM iam_bindings b WHERE b.organization_id = $1 AND b.principal_id = $2 AND b.policy_id = p.id)
                OR EXISTS (SELECT 1 FROM iam_group_members gm JOIN iam_group_policy_attachments gp
                    ON gp.organization_id = gm.organization_id AND gp.group_id = gm.group_id
                    WHERE gm.organization_id = $1 AND gm.principal_id = $2 AND gp.policy_id = p.id))
             ORDER BY p.id",
        )
        .bind(organization_id.0)
        .bind(membership.principal_id)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<Vec<PolicyDocument>, _>>()?;
        Ok(Some(AuthorizationContext {
            principal_id: PrincipalId(membership.principal_id),
            role: membership.role,
            policies,
            permissions_boundary: self
                .permissions_boundary(organization_id, PrincipalId(membership.principal_id))
                .await?,
        }))
    }

    pub async fn list_organizations(
        &self,
        user_id: UserId,
    ) -> Result<Vec<Organization>, StoreError> {
        sqlx::query_as::<_, OrganizationRow>(
            "SELECT o.id, o.slug, o.name, o.created_at
             FROM organizations o
             JOIN organization_memberships m ON m.organization_id = o.id
             JOIN principals p ON p.id = m.principal_id AND p.organization_id = m.organization_id
                              AND p.user_id = m.user_id AND p.enabled = true
             WHERE m.user_id = $1
             ORDER BY o.name, o.id",
        )
        .bind(user_id.0)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(Organization::try_from)
        .collect()
    }

    pub async fn rename_account(
        &self,
        account_id: OrganizationId,
        name: &str,
    ) -> Result<Organization, StoreError> {
        let row = sqlx::query_as::<_, OrganizationRow>(
            "UPDATE organizations SET name = $2, updated_at = now() WHERE id = $1
             RETURNING id, slug, name, created_at",
        )
        .bind(account_id.0)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::NotFound)?;
        Organization::try_from(row)
    }

    /// Creates a separate tenant and makes the authenticated user its owner.
    /// The membership and its principal must never exist independently.
    pub async fn create_organization(
        &self,
        user_id: UserId,
        slug: &str,
        name: &str,
    ) -> Result<Organization, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let display_name = sqlx::query_scalar::<_, String>(
            "SELECT display_name FROM users WHERE id = $1 AND status = 'active' FOR SHARE",
        )
        .bind(user_id.0)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::NotFound)?;
        let organization_id = OrganizationId::new();
        let principal_id = PrincipalId::new();
        let row = sqlx::query_as::<_, OrganizationRow>(
            "INSERT INTO organizations (id, slug, name) VALUES ($1, $2, $3)
             RETURNING id, slug, name, created_at",
        )
        .bind(organization_id.0)
        .bind(slug)
        .bind(name)
        .fetch_one(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO principals (id, organization_id, kind, name, user_id, quota_user_id, enabled)
             VALUES ($1, $2, 'user', $3, $4, $4, true)",
        )
        .bind(principal_id.0)
        .bind(organization_id.0)
        .bind(display_name)
        .bind(user_id.0)
        .execute(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO organization_memberships (organization_id, user_id, principal_id, role)
             VALUES ($1, $2, $3, 'owner')",
        )
        .bind(organization_id.0)
        .bind(user_id.0)
        .bind(principal_id.0)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Organization::try_from(row)
    }

    pub async fn organization(
        &self,
        organization_id: OrganizationId,
    ) -> Result<Option<Organization>, StoreError> {
        sqlx::query_as::<_, OrganizationRow>(
            "SELECT id, slug, name, created_at FROM organizations WHERE id = $1",
        )
        .bind(organization_id.0)
        .fetch_optional(&self.pool)
        .await?
        .map(Organization::try_from)
        .transpose()
    }

    pub async fn reserve_registry_credential(
        &self,
        organization_id: OrganizationId,
        principal_id: PrincipalId,
        name: &str,
    ) -> Result<RegistryCredentialRecord, StoreError> {
        let mut transaction = self.pool.begin().await?;
        lock_tenant_allocations(&mut transaction, organization_id).await?;
        let quota = resource_quota_in_transaction(&mut transaction, organization_id).await?;
        let active = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM registry_credentials
             WHERE organization_id = $1 AND status IN ('provisioning', 'active')",
        )
        .bind(organization_id.0)
        .fetch_one(&mut *transaction)
        .await?;
        if active >= i64::from(quota.registry.max_credentials) {
            transaction.rollback().await?;
            return Err(StoreError::RequestRejected(format!(
                "registry credential limit exceeded: limit is {}",
                quota.registry.max_credentials
            )));
        }
        let enabled: bool = sqlx::query_scalar(
            "SELECT organization_registry_credentials_enabled FROM cloud_security_activation WHERE singleton = true",
        ).fetch_one(&mut *transaction).await?;
        if enabled {
            let (cloud_id, value) = sqlx::query_as::<_, (Uuid, Value)>(
                "SELECT c.id, COALESCE(q.limits, d.limits)
                 FROM cloud_organization_accounts a
                 JOIN cloud_organizations c ON c.id = a.organization_id
                 CROSS JOIN resource_quota_defaults d
                 LEFT JOIN organization_resource_quotas q ON q.organization_id = c.management_account_id
                 WHERE a.account_id = $1 AND d.singleton = true",
            ).bind(organization_id.0).fetch_optional(&mut *transaction).await?
                .ok_or(StoreError::NotFound)?;
            let limit = parse_resource_quota(value)?.registry.max_credentials;
            let organization_active: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM registry_credentials c
                 JOIN cloud_organization_accounts a ON a.account_id = c.organization_id
                 WHERE a.organization_id = $1 AND c.status IN ('provisioning', 'active')",
            )
            .bind(cloud_id)
            .fetch_one(&mut *transaction)
            .await?;
            if organization_active >= i64::from(limit) {
                return Err(StoreError::RequestRejected(format!(
                    "cloud organization registry credential limit exceeded: limit is {limit}"
                )));
            }
        }
        let record = sqlx::query_as::<_, RegistryCredentialRecord>(
            "INSERT INTO registry_credentials
                (id, organization_id, created_by, name, status)
             SELECT $1, $2, p.id, $4, 'provisioning'
             FROM principals p
             WHERE p.id = $3 AND p.organization_id = $2 AND p.enabled = true
             RETURNING id, name, username, harbor_robot_id, status, created_at",
        )
        .bind(Uuid::now_v7())
        .bind(organization_id.0)
        .bind(principal_id.0)
        .bind(name)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::NotFound)?;
        transaction.commit().await?;
        Ok(record)
    }

    pub async fn activate_registry_credential(
        &self,
        organization_id: OrganizationId,
        credential_id: Uuid,
        harbor_robot_id: i64,
        username: &str,
    ) -> Result<RegistryCredentialRecord, StoreError> {
        sqlx::query_as::<_, RegistryCredentialRecord>(
            "UPDATE registry_credentials
             SET harbor_robot_id = $3, username = $4, status = 'active'
             WHERE id = $1 AND organization_id = $2 AND status = 'provisioning'
             RETURNING id, name, username, harbor_robot_id, status, created_at",
        )
        .bind(credential_id)
        .bind(organization_id.0)
        .bind(harbor_robot_id)
        .bind(username)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::Conflict)
    }

    pub async fn cancel_registry_credential_reservation(
        &self,
        organization_id: OrganizationId,
        credential_id: Uuid,
    ) -> Result<(), StoreError> {
        sqlx::query(
            "DELETE FROM registry_credentials
             WHERE id = $1 AND organization_id = $2 AND status = 'provisioning'",
        )
        .bind(credential_id)
        .bind(organization_id.0)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_registry_credentials(
        &self,
        organization_id: OrganizationId,
    ) -> Result<Vec<RegistryCredentialRecord>, StoreError> {
        sqlx::query_as::<_, RegistryCredentialRecord>(
            "SELECT id, name, username, harbor_robot_id, status, created_at
             FROM registry_credentials
             WHERE organization_id = $1 AND status = 'active'
             ORDER BY created_at DESC, id DESC
             LIMIT 100",
        )
        .bind(organization_id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    pub async fn registry_credential_for_delete(
        &self,
        organization_id: OrganizationId,
        credential_id: Uuid,
    ) -> Result<RegistryCredentialRecord, StoreError> {
        sqlx::query_as::<_, RegistryCredentialRecord>(
            "SELECT id, name, username, harbor_robot_id, status, created_at
             FROM registry_credentials
             WHERE id = $1 AND organization_id = $2 AND status = 'active'",
        )
        .bind(credential_id)
        .bind(organization_id.0)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::NotFound)
    }

    pub async fn delete_registry_credential(
        &self,
        organization_id: OrganizationId,
        credential_id: Uuid,
    ) -> Result<(), StoreError> {
        let deleted = sqlx::query(
            "DELETE FROM registry_credentials
             WHERE id = $1 AND organization_id = $2 AND status = 'active'",
        )
        .bind(credential_id)
        .bind(organization_id.0)
        .execute(&self.pool)
        .await?;
        if deleted.rows_affected() == 0 {
            return Err(StoreError::NotFound);
        }
        Ok(())
    }

    pub async fn list_projects(
        &self,
        organization_id: OrganizationId,
    ) -> Result<Vec<Project>, StoreError> {
        sqlx::query_as::<_, ProjectRow>(
            "SELECT id, organization_id, slug, name, created_at
             FROM projects
             WHERE organization_id = $1
             ORDER BY name, id",
        )
        .bind(organization_id.0)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(Project::try_from)
        .collect()
    }

    pub async fn rename_project(
        &self,
        organization_id: OrganizationId,
        project_id: ProjectId,
        name: &str,
    ) -> Result<Project, StoreError> {
        let row = sqlx::query_as::<_, ProjectRow>(
            "UPDATE projects SET name = $3, updated_at = now()
             WHERE organization_id = $1 AND id = $2
             RETURNING id, organization_id, slug, name, created_at",
        )
        .bind(organization_id.0)
        .bind(project_id.0)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::NotFound)?;
        Project::try_from(row)
    }

    pub async fn create_project(
        &self,
        organization_id: OrganizationId,
        slug: &str,
        name: &str,
    ) -> Result<Project, StoreError> {
        let row = sqlx::query_as::<_, ProjectRow>(
            "INSERT INTO projects (id, organization_id, slug, name)
             VALUES ($1, $2, $3, $4)
             RETURNING id, organization_id, slug, name, created_at",
        )
        .bind(ProjectId::new().0)
        .bind(organization_id.0)
        .bind(slug)
        .bind(name)
        .fetch_one(&self.pool)
        .await?;
        Project::try_from(row)
    }

    pub async fn list_principals(
        &self,
        organization_id: OrganizationId,
    ) -> Result<Vec<Principal>, StoreError> {
        sqlx::query_as::<_, PrincipalRow>(
            "SELECT id, organization_id, kind, name, user_id, enabled, created_at
             FROM principals WHERE organization_id = $1
             ORDER BY name, id",
        )
        .bind(organization_id.0)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(Principal::try_from)
        .collect()
    }

    pub async fn rename_iam_user(
        &self,
        organization_id: OrganizationId,
        principal_id: PrincipalId,
        name: &str,
    ) -> Result<Principal, StoreError> {
        let row = sqlx::query_as::<_, PrincipalRow>(
            "UPDATE principals SET name = $3, updated_at = now()
             WHERE organization_id = $1 AND id = $2 AND kind = 'user'
             RETURNING id, organization_id, kind, name, user_id, enabled, created_at",
        )
        .bind(organization_id.0)
        .bind(principal_id.0)
        .bind(name)
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::NotFound)?;
        Principal::try_from(row)
    }

    pub async fn create_service_account(
        &self,
        organization_id: OrganizationId,
        name: &str,
    ) -> Result<Principal, StoreError> {
        self.create_service_account_owned(organization_id, name, None)
            .await
    }

    pub async fn create_service_account_owned(
        &self,
        organization_id: OrganizationId,
        name: &str,
        quota_user_id: Option<UserId>,
    ) -> Result<Principal, StoreError> {
        let row = sqlx::query_as::<_, PrincipalRow>(
            "INSERT INTO principals
                (id, organization_id, kind, name, enabled, quota_user_id)
             SELECT $1, $2, 'service_account', $3, true, $4
             WHERE $4::uuid IS NULL OR EXISTS
                 (SELECT 1 FROM organization_memberships WHERE organization_id = $2 AND user_id = $4)
             RETURNING id, organization_id, kind, name, user_id, enabled, created_at",
        )
        .bind(PrincipalId::new().0)
        .bind(organization_id.0)
        .bind(name)
        .bind(quota_user_id.map(|id| id.0))
        .fetch_optional(&self.pool)
        .await?.ok_or(StoreError::NotFound)?;
        Principal::try_from(row)
    }

    pub async fn create_api_key(
        &self,
        organization_id: OrganizationId,
        principal_id: PrincipalId,
        name: &str,
        prefix: &str,
        secret_hash: &[u8; 32],
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<Uuid, StoreError> {
        let id = Uuid::now_v7();
        let result = sqlx::query(
            "INSERT INTO api_keys
                (id, organization_id, principal_id, name, prefix, secret_hash, expires_at)
             SELECT $1, $2, p.id, $4, $5, $6, $7
             FROM principals p
             WHERE p.id = $3 AND p.organization_id = $2
               AND p.kind = 'service_account' AND p.enabled = true
               AND NOT EXISTS (SELECT 1 FROM iam_roles role WHERE role.principal_id = p.id)",
        )
        .bind(id)
        .bind(organization_id.0)
        .bind(principal_id.0)
        .bind(name)
        .bind(prefix)
        .bind(secret_hash.as_slice())
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::NotFound);
        }
        Ok(id)
    }

    pub async fn list_api_keys(
        &self,
        organization_id: OrganizationId,
        principal_id: PrincipalId,
    ) -> Result<Vec<ApiKeyRecord>, StoreError> {
        sqlx::query_as::<_, ApiKeyRecord>(
            "SELECT id, organization_id, principal_id, name, prefix, expires_at,
                    last_used_at, revoked_at, created_at
             FROM api_keys
             WHERE organization_id = $1 AND principal_id = $2
             ORDER BY created_at DESC, id DESC",
        )
        .bind(organization_id.0)
        .bind(principal_id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    pub async fn authenticate_api_key(
        &self,
        prefix: &str,
        secret_hash: &[u8; 32],
    ) -> Result<Option<ApiKeyPrincipal>, StoreError> {
        sqlx::query_as::<_, ApiKeyPrincipal>(
            "UPDATE api_keys k
             SET last_used_at = now()
             FROM principals p
             WHERE k.prefix = $1
               AND k.secret_hash = $2
               AND k.revoked_at IS NULL
               AND (k.expires_at IS NULL OR k.expires_at > now())
               AND p.id = k.principal_id
               AND p.organization_id = k.organization_id
               AND p.enabled = true
             RETURNING k.id AS api_key_id, k.organization_id, k.principal_id",
        )
        .bind(prefix)
        .bind(secret_hash.as_slice())
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    pub async fn authorization_context_for_principal(
        &self,
        principal_id: PrincipalId,
        organization_id: OrganizationId,
    ) -> Result<Option<AuthorizationContext>, StoreError> {
        let exists = sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(
                SELECT 1 FROM principals p LEFT JOIN users u ON u.id=p.user_id
                WHERE p.id = $1 AND p.organization_id = $2 AND p.enabled = true
                  AND (p.user_id IS NULL OR u.status='active')
             )",
        )
        .bind(principal_id.0)
        .bind(organization_id.0)
        .fetch_one(&self.pool)
        .await?;
        if !exists {
            return Ok(None);
        }
        let policies = sqlx::query_scalar::<_, Value>(
            "SELECT p.document FROM iam_policies p
             WHERE p.organization_id = $1 AND (
                EXISTS (SELECT 1 FROM iam_bindings b WHERE b.organization_id = $1 AND b.principal_id = $2 AND b.policy_id = p.id)
                OR EXISTS (SELECT 1 FROM iam_group_members gm JOIN iam_group_policy_attachments gp
                    ON gp.organization_id = gm.organization_id AND gp.group_id = gm.group_id
                    WHERE gm.organization_id = $1 AND gm.principal_id = $2 AND gp.policy_id = p.id))
             ORDER BY p.id",
        )
        .bind(organization_id.0)
        .bind(principal_id.0)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(serde_json::from_value)
        .collect::<Result<Vec<PolicyDocument>, _>>()?;
        Ok(Some(AuthorizationContext {
            principal_id,
            role: "service_account".into(),
            policies,
            permissions_boundary: self
                .permissions_boundary(organization_id, principal_id)
                .await?,
        }))
    }

    pub async fn list_policies(
        &self,
        organization_id: OrganizationId,
    ) -> Result<Vec<IamPolicy>, StoreError> {
        sqlx::query_as::<_, PolicyRow>(
            "SELECT id, organization_id, name, document, semantics_digest,
                    created_at, updated_at
             FROM iam_policies WHERE organization_id = $1
             ORDER BY name, id",
        )
        .bind(organization_id.0)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(IamPolicy::try_from)
        .collect()
    }

    pub async fn create_policy(
        &self,
        organization_id: OrganizationId,
        name: &str,
        document: &PolicyDocument,
        semantics_digest: &str,
    ) -> Result<IamPolicy, StoreError> {
        let row = sqlx::query_as::<_, PolicyRow>(
            "INSERT INTO iam_policies
                (id, organization_id, name, document, semantics_digest)
             VALUES ($1, $2, $3, $4, $5)
             RETURNING id, organization_id, name, document, semantics_digest,
                       created_at, updated_at",
        )
        .bind(PolicyId::new().0)
        .bind(organization_id.0)
        .bind(name)
        .bind(serde_json::to_value(document)?)
        .bind(semantics_digest)
        .fetch_one(&self.pool)
        .await?;
        IamPolicy::try_from(row)
    }

    pub async fn create_binding(
        &self,
        organization_id: OrganizationId,
        principal_id: PrincipalId,
        policy_id: PolicyId,
    ) -> Result<Uuid, StoreError> {
        let id = Uuid::now_v7();
        let result = sqlx::query(
            "INSERT INTO iam_bindings
                (id, organization_id, principal_id, policy_id)
             SELECT $1, $2, p.id, i.id
             FROM principals p, iam_policies i
             WHERE p.id = $3 AND p.organization_id = $2
               AND i.id = $4 AND i.organization_id = $2
               AND NOT EXISTS (SELECT 1 FROM identity_center_account_roles r WHERE r.account_id=$2 AND r.role_principal_id=p.id)",
        )
        .bind(id)
        .bind(organization_id.0)
        .bind(principal_id.0)
        .bind(policy_id.0)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::NotFound);
        }
        Ok(id)
    }

    pub async fn list_service_instances(
        &self,
        organization_id: OrganizationId,
        project_id: Option<ProjectId>,
        provider: Option<&str>,
    ) -> Result<Vec<ServiceInstance>, StoreError> {
        sqlx::query_as::<_, ServiceRow>(
            "SELECT id, organization_id, project_id, provider, name, generation,
                    state, spec, status, created_at, updated_at
             FROM service_instances
             WHERE organization_id = $1
               AND ($2::uuid IS NULL OR project_id = $2)
               AND ($3::text IS NULL OR provider = $3)
             ORDER BY created_at DESC, id DESC",
        )
        .bind(organization_id.0)
        .bind(project_id.map(|id| id.0))
        .bind(provider)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(ServiceInstance::try_from)
        .collect()
    }

    pub async fn list_ready_flow_metric_targets(
        &self,
    ) -> Result<Vec<RealtimeMetricCollectionTarget>, StoreError> {
        let rows = sqlx::query_as::<_, RealtimeMetricCollectionTargetRow>(
            "SELECT id, organization_id, project_id
             FROM service_instances
             WHERE provider = 'flow' AND state = 'ready'
             ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(RealtimeMetricCollectionTarget::from)
            .collect())
    }

    /// Control-plane inventory for the owner quota overview. Includes deleting
    /// buckets until their provider resources have actually been removed.
    pub async fn list_syouyu_usage_targets(&self) -> Result<Vec<ServiceInstance>, StoreError> {
        sqlx::query_as::<_, ServiceRow>(
            "SELECT id, organization_id, project_id, provider, name, generation,
                    state, spec, status, created_at, updated_at
             FROM service_instances WHERE provider = 'syouyu' ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(ServiceInstance::try_from)
        .collect()
    }

    pub async fn record_realtime_metric_sample(
        &self,
        service_instance_id: ServiceInstanceId,
        sampled_at: DateTime<Utc>,
        sample: &NewRealtimeMetricSample,
    ) -> Result<(), StoreError> {
        let result = sqlx::query(
            "INSERT INTO realtime_metric_samples
                (service_instance_id, sampled_at, measured_at, active_rooms,
                 concurrent_connections, sfu_participants, p2p_connections,
                 ingress_bytes, egress_bytes, transferred_bytes, turn_allocations,
                 room_limit)
             SELECT $1,
                    date_bin(INTERVAL '15 seconds', $2,
                             TIMESTAMPTZ '1970-01-01 00:00:00+00'),
                    $3, $4, $5, $6, $7, $8, $9, $10, $11, $12
             FROM service_instances
             WHERE id = $1 AND provider = 'flow'
             ON CONFLICT (service_instance_id, sampled_at) DO UPDATE
             SET measured_at = EXCLUDED.measured_at,
                 active_rooms = EXCLUDED.active_rooms,
                 concurrent_connections = EXCLUDED.concurrent_connections,
                 sfu_participants = EXCLUDED.sfu_participants,
                 p2p_connections = EXCLUDED.p2p_connections,
                 ingress_bytes = EXCLUDED.ingress_bytes,
                 egress_bytes = EXCLUDED.egress_bytes,
                 transferred_bytes = EXCLUDED.transferred_bytes,
                 turn_allocations = EXCLUDED.turn_allocations,
                 room_limit = EXCLUDED.room_limit
             WHERE EXCLUDED.measured_at >= realtime_metric_samples.measured_at",
        )
        .bind(service_instance_id.0)
        .bind(sampled_at)
        .bind(sample.measured_at)
        .bind(sample.active_rooms)
        .bind(sample.concurrent_connections)
        .bind(sample.sfu_participants)
        .bind(sample.p2p_connections)
        .bind(sample.ingress_bytes)
        .bind(sample.egress_bytes)
        .bind(sample.transferred_bytes)
        .bind(sample.turn_allocations)
        .bind(sample.room_limit)
        .execute(&self.pool)
        .await?;
        if result.rows_affected() == 0 {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (
                     SELECT 1 FROM service_instances
                     WHERE id = $1 AND provider = 'flow'
                 )",
            )
            .bind(service_instance_id.0)
            .fetch_one(&self.pool)
            .await?;
            if !exists {
                return Err(StoreError::NotFound);
            }
        }
        Ok(())
    }

    pub async fn realtime_metric_history(
        &self,
        service_instance_id: ServiceInstanceId,
        since: DateTime<Utc>,
        bucket_seconds: i64,
    ) -> Result<Vec<RealtimeMetricHistorySample>, StoreError> {
        if bucket_seconds <= 0 {
            return Err(StoreError::Invariant(
                "metric history bucket must be positive",
            ));
        }
        sqlx::query_as::<_, RealtimeMetricHistorySample>(
            "WITH bucketed AS (
                 SELECT date_bin(
                            make_interval(secs => $3::double precision),
                            sampled_at,
                            TIMESTAMPTZ '1970-01-01 00:00:00+00'
                        ) AS bucket_at,
                        sampled_at AS recorded_at,
                        measured_at, active_rooms, concurrent_connections,
                        sfu_participants, p2p_connections, ingress_bytes,
                        egress_bytes, transferred_bytes, turn_allocations,
                        room_limit
                 FROM realtime_metric_samples
                 WHERE service_instance_id = $1 AND sampled_at >= $2
             ), latest AS (
                 SELECT DISTINCT ON (bucket_at)
                        bucket_at AS sampled_at, measured_at, active_rooms,
                        concurrent_connections, sfu_participants, p2p_connections,
                        ingress_bytes, egress_bytes, transferred_bytes,
                        turn_allocations, room_limit
                 FROM bucketed
                 ORDER BY bucket_at, recorded_at DESC
             ), bounded AS (
                 SELECT *
                 FROM latest
                 ORDER BY sampled_at DESC
                 LIMIT $4
             )
             SELECT sampled_at, measured_at, active_rooms,
                    concurrent_connections, sfu_participants, p2p_connections,
                    ingress_bytes, egress_bytes, transferred_bytes,
                    turn_allocations, room_limit
             FROM bounded
             ORDER BY sampled_at",
        )
        .bind(service_instance_id.0)
        .bind(since)
        .bind(bucket_seconds)
        .bind(MAX_REALTIME_METRIC_HISTORY_SAMPLES)
        .fetch_all(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    pub async fn create_flow_developer_credential(
        &self,
        input: NewFlowDeveloperCredential<'_>,
    ) -> Result<FlowDeveloperCredentialRecord, StoreError> {
        if input.permissions.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(StoreError::Conflict);
        }
        let mut transaction = self.pool.begin().await?;
        lock_tenant_allocations(&mut transaction, input.organization_id).await?;
        let quota = resource_quota_in_transaction(&mut transaction, input.organization_id).await?;
        let service_owner = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT quota_user_id
             FROM service_instances
             WHERE id = $1 AND organization_id = $2 AND provider = 'flow'
             FOR UPDATE",
        )
        .bind(input.service_instance_id.0)
        .bind(input.organization_id.0)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::NotFound)?;
        let member_quota = if let Some(user_id) = service_owner {
            Some(
                organizations::member_quota_in_transaction(
                    &mut transaction,
                    input.organization_id,
                    UserId(user_id),
                    &quota,
                )
                .await?,
            )
        } else {
            None
        };
        let active_count = sqlx::query_scalar::<_, i64>(
            "SELECT count(*)
             FROM flow_developer_credentials
             WHERE service_instance_id = $1
               AND revoked_at IS NULL
               AND expires_at > now()",
        )
        .bind(input.service_instance_id.0)
        .fetch_one(&mut *transaction)
        .await?;
        let credential_limit = member_quota.as_ref().map_or(
            quota.flow.max_developer_credentials_per_service,
            |member| {
                member
                    .flow
                    .max_developer_credentials_per_service
                    .min(quota.flow.max_developer_credentials_per_service)
            },
        );
        if active_count >= i64::from(credential_limit) {
            transaction.rollback().await?;
            return Err(StoreError::RequestRejected(format!(
                "Flow developer credential limit exceeded: limit is {} per service",
                credential_limit
            )));
        }
        let row = sqlx::query_as::<_, FlowDeveloperCredentialRecord>(
            "INSERT INTO flow_developer_credentials
                (id, organization_id, service_instance_id, created_by, name,
                 prefix, secret_hash, permissions, expires_at, created_at)
             SELECT $1, $2, $3, p.id, $5, $6, $7, $8, $9, $10
             FROM principals p
             WHERE p.id = $4 AND p.organization_id = $2 AND p.enabled = true
             RETURNING id, name, prefix, permissions, expires_at, last_used_at,
                       revoked_at, created_at",
        )
        .bind(Uuid::now_v7())
        .bind(input.organization_id.0)
        .bind(input.service_instance_id.0)
        .bind(input.created_by.0)
        .bind(input.name)
        .bind(input.prefix)
        .bind(input.secret_hash.as_slice())
        .bind(input.permissions.to_vec())
        .bind(input.expires_at)
        .bind(input.created_at)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::NotFound)?;
        transaction.commit().await?;
        Ok(row)
    }

    pub async fn list_flow_developer_credentials(
        &self,
        organization_id: OrganizationId,
        service_instance_id: ServiceInstanceId,
        limit: i64,
    ) -> Result<Vec<FlowDeveloperCredentialRecord>, StoreError> {
        sqlx::query_as::<_, FlowDeveloperCredentialRecord>(
            "SELECT c.id, c.name, c.prefix, c.permissions, c.expires_at,
                    c.last_used_at, c.revoked_at, c.created_at
             FROM flow_developer_credentials c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.organization_id = $1
               AND c.service_instance_id = $2
               AND s.organization_id = $1
               AND s.provider = 'flow'
             ORDER BY c.created_at DESC, c.id DESC
             LIMIT $3",
        )
        .bind(organization_id.0)
        .bind(service_instance_id.0)
        .bind(limit.clamp(1, MAX_FLOW_DEVELOPER_CREDENTIAL_LIST_SIZE))
        .fetch_all(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    pub async fn flow_developer_credential(
        &self,
        organization_id: OrganizationId,
        service_instance_id: ServiceInstanceId,
        credential_id: Uuid,
    ) -> Result<Option<FlowDeveloperCredentialRecord>, StoreError> {
        sqlx::query_as::<_, FlowDeveloperCredentialRecord>(
            "SELECT id, name, prefix, permissions, expires_at, last_used_at,
                    revoked_at, created_at
             FROM flow_developer_credentials
             WHERE id = $1 AND organization_id = $2 AND service_instance_id = $3",
        )
        .bind(credential_id)
        .bind(organization_id.0)
        .bind(service_instance_id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    /// Resolve an active credential without exposing its secret or granting
    /// access. The caller must evaluate the issuer's current IAM and SCPs.
    pub async fn flow_developer_credential_issuer(
        &self,
        prefix: &str,
        secret_hash: &[u8; 32],
    ) -> Result<Option<FlowDeveloperCredentialIssuer>, StoreError> {
        sqlx::query_as::<_, FlowDeveloperCredentialIssuer>(
            "SELECT c.id AS credential_id, c.organization_id, c.service_instance_id,
                    c.created_by AS principal_id, p.user_id,
                    EXISTS(SELECT 1 FROM iam_roles r WHERE r.principal_id = p.id) AS is_iam_role
             FROM flow_developer_credentials c
             JOIN principals p ON p.id = c.created_by AND p.organization_id = c.organization_id
             WHERE c.prefix = $1 AND c.secret_hash = $2
               AND c.revoked_at IS NULL AND c.expires_at > now()",
        )
        .bind(prefix)
        .bind(secret_hash.as_slice())
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    pub async fn revoke_flow_developer_credential(
        &self,
        organization_id: OrganizationId,
        service_instance_id: ServiceInstanceId,
        credential_id: Uuid,
        principal_id: PrincipalId,
    ) -> Result<FlowDeveloperCredentialRevocation, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let scope = sqlx::query_as::<_, FlowDeveloperCredentialMutationScopeRow>(
            "SELECT c.id AS credential_id, c.revoked_at, c.organization_id,
                    c.service_instance_id, s.project_id, s.generation
             FROM flow_developer_credentials c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.id = $1 AND c.organization_id = $2
               AND c.service_instance_id = $3 AND s.provider = 'flow'
             FOR UPDATE OF c",
        )
        .bind(credential_id)
        .bind(organization_id.0)
        .bind(service_instance_id.0)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(scope) = scope else {
            transaction.commit().await?;
            return Ok(FlowDeveloperCredentialRevocation {
                credential_revoked: false,
                contexts_revoked: 0,
            });
        };
        let credential_revoked = scope.revoked_at.is_none();
        if credential_revoked {
            sqlx::query("UPDATE flow_developer_credentials SET revoked_at = now() WHERE id = $1")
                .bind(credential_id)
                .execute(&mut *transaction)
                .await?;
        }
        let contexts_revoked =
            cascade_flow_developer_credential_contexts(&mut transaction, &scope, principal_id)
                .await?;
        transaction.commit().await?;
        Ok(FlowDeveloperCredentialRevocation {
            credential_revoked,
            contexts_revoked,
        })
    }

    pub async fn rotate_flow_developer_credential(
        &self,
        organization_id: OrganizationId,
        service_instance_id: ServiceInstanceId,
        credential_id: Uuid,
        prefix: &str,
        secret_hash: &[u8; 32],
        principal_id: PrincipalId,
    ) -> Result<FlowDeveloperCredentialRotation, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let scope = sqlx::query_as::<_, FlowDeveloperCredentialMutationScopeRow>(
            "SELECT c.id AS credential_id, c.revoked_at, c.organization_id,
                    c.service_instance_id, s.project_id, s.generation
             FROM flow_developer_credentials c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.id = $1 AND c.organization_id = $2
               AND c.service_instance_id = $3 AND c.revoked_at IS NULL
               AND c.expires_at > now() AND s.provider = 'flow'
             FOR UPDATE OF c",
        )
        .bind(credential_id)
        .bind(organization_id.0)
        .bind(service_instance_id.0)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::Conflict)?;
        let row = sqlx::query_as::<_, FlowDeveloperCredentialRecord>(
            "UPDATE flow_developer_credentials
             SET prefix = $4, secret_hash = $5, last_used_at = NULL
             WHERE id = $1 AND organization_id = $2 AND service_instance_id = $3
             RETURNING id, name, prefix, permissions, expires_at, last_used_at,
                       revoked_at, created_at",
        )
        .bind(credential_id)
        .bind(organization_id.0)
        .bind(service_instance_id.0)
        .bind(prefix)
        .bind(secret_hash.as_slice())
        .fetch_one(&mut *transaction)
        .await?;
        let contexts_revoked =
            cascade_flow_developer_credential_contexts(&mut transaction, &scope, principal_id)
                .await?;
        transaction.commit().await?;
        Ok(FlowDeveloperCredentialRotation {
            credential: row,
            contexts_revoked,
        })
    }

    pub async fn record_flow_access_context(
        &self,
        input: &NewFlowAccessContext<'_>,
    ) -> Result<(), StoreError> {
        let mut transaction = self.pool.begin().await?;
        lock_flow_access_context_retention(&mut transaction, input.service_instance_id).await?;
        let result = sqlx::query(
            "INSERT INTO flow_access_contexts
                (context_id, organization_id, project_id, service_instance_id,
                 credential_id, principal_id, permissions, issued_at, expires_at)
             SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9
             FROM service_instances s
             WHERE s.id = $4 AND s.organization_id = $2 AND s.project_id = $3
               AND s.provider = 'flow' AND s.state = 'ready'",
        )
        .bind(input.context_id)
        .bind(input.organization_id.0)
        .bind(input.project_id.0)
        .bind(input.service_instance_id.0)
        .bind(input.credential_id)
        .bind(input.principal_id.0)
        .bind(input.permissions.to_vec())
        .bind(input.issued_at)
        .bind(input.expires_at)
        .execute(&mut *transaction)
        .await?;
        if result.rows_affected() != 1 {
            return Err(StoreError::Conflict);
        }
        prune_flow_access_context_history(&mut transaction, input.service_instance_id).await?;
        transaction.commit().await?;
        Ok(())
    }

    pub async fn mint_flow_access_context_with_developer_credential(
        &self,
        input: &DeveloperCredentialMint<'_>,
    ) -> Result<DeveloperCredentialMintOutcome, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let row = sqlx::query_as::<_, DeveloperCredentialMintRow>(
            "SELECT c.id AS credential_id, c.created_by, c.organization_id,
                    c.service_instance_id, c.permissions, s.project_id,
                    s.state AS service_state, s.spec AS service_spec
             FROM flow_developer_credentials c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.prefix = $1 AND c.secret_hash = $2
               AND c.revoked_at IS NULL AND c.expires_at > now()
               AND s.provider = 'flow'
             FOR UPDATE OF c",
        )
        .bind(input.prefix)
        .bind(input.secret_hash.as_slice())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(row) = row else {
            transaction.rollback().await?;
            return Ok(DeveloperCredentialMintOutcome::InvalidCredential);
        };
        if row.service_state != "ready" {
            transaction.rollback().await?;
            return Ok(DeveloperCredentialMintOutcome::ServiceInstanceNotReady);
        }
        if !input
            .permissions
            .iter()
            .all(|permission| row.permissions.contains(permission))
        {
            transaction.rollback().await?;
            return Ok(DeveloperCredentialMintOutcome::PermissionDenied);
        }
        let service_instance_id = ServiceInstanceId(row.service_instance_id);
        lock_flow_access_context_retention(&mut transaction, service_instance_id).await?;
        sqlx::query(
            "INSERT INTO flow_access_contexts
                (context_id, organization_id, project_id, service_instance_id,
                 credential_id, principal_id, permissions, issued_at, expires_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(input.context_id)
        .bind(row.organization_id)
        .bind(row.project_id)
        .bind(row.service_instance_id)
        .bind(row.credential_id)
        .bind(input.principal_id.0)
        .bind(input.permissions.to_vec())
        .bind(input.issued_at)
        .bind(input.expires_at)
        .execute(&mut *transaction)
        .await?;
        prune_flow_access_context_history(&mut transaction, service_instance_id).await?;
        sqlx::query("UPDATE flow_developer_credentials SET last_used_at = now() WHERE id = $1")
            .bind(row.credential_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "INSERT INTO audit_events
                (organization_id, principal_id, request_id, action, resource,
                 decision, reason, metadata)
             VALUES ($1, $2, $3, 'realtime:MintAccessCredential', $4,
                     'allow', 'developer_credential_scope', $5)",
        )
        .bind(row.organization_id)
        .bind(row.created_by)
        .bind(input.context_id.to_string())
        .bind(format!(
            "hc:org:{}:realtime/service/{}",
            row.organization_id, row.service_instance_id
        ))
        .bind(serde_json::json!({
            "authentication": {
                "actor": "flow_developer_credential",
                "credential_id": row.credential_id,
            },
            "context_id": input.context_id,
            "service_instance_id": ServiceInstanceId(row.service_instance_id),
            "issued_principal_id": input.principal_id,
            "permissions": input.permissions,
            "expires_at": input.expires_at,
        }))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(DeveloperCredentialMintOutcome::Issued(
            DeveloperCredentialMintScope {
                credential_id: row.credential_id,
                organization_id: OrganizationId(row.organization_id),
                project_id: ProjectId(row.project_id),
                service_instance_id: ServiceInstanceId(row.service_instance_id),
                service_spec: row.service_spec,
            },
        ))
    }

    pub async fn list_flow_access_contexts(
        &self,
        organization_id: OrganizationId,
        service_instance_id: ServiceInstanceId,
        limit: i64,
    ) -> Result<Vec<FlowAccessContextRecord>, StoreError> {
        sqlx::query_as::<_, FlowAccessContextRecord>(
            "SELECT c.context_id, c.credential_id, c.principal_id, c.permissions,
                    c.issued_at, c.expires_at, c.revoked_at
             FROM flow_access_contexts c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.organization_id = $1 AND c.service_instance_id = $2
               AND s.organization_id = $1 AND s.provider = 'flow'
             ORDER BY c.issued_at DESC, c.context_id DESC
             LIMIT $3",
        )
        .bind(organization_id.0)
        .bind(service_instance_id.0)
        .bind(limit.clamp(1, MAX_FLOW_ACCESS_CONTEXT_LIST_SIZE))
        .fetch_all(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    pub async fn list_flow_access_contexts_for_developer_credential(
        &self,
        prefix: &str,
        secret_hash: &[u8; 32],
        limit: i64,
    ) -> Result<Option<Vec<FlowAccessContextRecord>>, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let credential_id = sqlx::query_scalar::<_, Uuid>(
            "SELECT c.id
             FROM flow_developer_credentials c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.prefix = $1 AND c.secret_hash = $2
               AND c.revoked_at IS NULL AND c.expires_at > now()
               AND s.provider = 'flow'
             FOR UPDATE OF c",
        )
        .bind(prefix)
        .bind(secret_hash.as_slice())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(credential_id) = credential_id else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let items = sqlx::query_as::<_, FlowAccessContextRecord>(
            "SELECT context_id, credential_id, principal_id, permissions,
                    issued_at, expires_at, revoked_at
             FROM flow_access_contexts
             WHERE credential_id = $1
             ORDER BY issued_at DESC, context_id DESC
             LIMIT $2",
        )
        .bind(credential_id)
        .bind(limit.clamp(1, MAX_FLOW_ACCESS_CONTEXT_LIST_SIZE))
        .fetch_all(&mut *transaction)
        .await?;
        sqlx::query("UPDATE flow_developer_credentials SET last_used_at = now() WHERE id = $1")
            .bind(credential_id)
            .execute(&mut *transaction)
            .await?;
        transaction.commit().await?;
        Ok(Some(items))
    }

    pub async fn revoke_flow_access_context_with_developer_credential(
        &self,
        prefix: &str,
        secret_hash: &[u8; 32],
        context_id: Uuid,
    ) -> Result<Option<bool>, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let credential = sqlx::query_as::<_, DeveloperCredentialContextScopeRow>(
            "SELECT c.id AS credential_id, c.created_by, c.organization_id,
                    c.service_instance_id, s.project_id, s.generation
             FROM flow_developer_credentials c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.prefix = $1 AND c.secret_hash = $2
               AND c.revoked_at IS NULL AND c.expires_at > now()
               AND s.provider = 'flow'
             FOR UPDATE OF c",
        )
        .bind(prefix)
        .bind(secret_hash.as_slice())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(credential) = credential else {
            transaction.rollback().await?;
            return Ok(None);
        };
        let context = sqlx::query_as::<_, DeveloperCredentialContextRevocationRow>(
            "SELECT principal_id, expires_at, revoked_at
             FROM flow_access_contexts
             WHERE context_id = $1 AND credential_id = $2
               AND organization_id = $3 AND service_instance_id = $4
             FOR UPDATE",
        )
        .bind(context_id)
        .bind(credential.credential_id)
        .bind(credential.organization_id)
        .bind(credential.service_instance_id)
        .fetch_optional(&mut *transaction)
        .await?;
        let changed = context
            .as_ref()
            .is_some_and(|context| context.revoked_at.is_none());
        if let Some(context) = context
            .as_ref()
            .filter(|context| context.revoked_at.is_none())
        {
            sqlx::query("UPDATE flow_access_contexts SET revoked_at = now() WHERE context_id = $1")
                .bind(context_id)
                .execute(&mut *transaction)
                .await?;
            sqlx::query(
                "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
                 VALUES ($1, 'principal-context.revoke', $2, $3)",
            )
            .bind(Uuid::now_v7())
            .bind(context_id)
            .bind(serde_json::json!({
                "context_id": context_id,
                "service_instance_id": ServiceInstanceId(credential.service_instance_id),
                "organization_id": OrganizationId(credential.organization_id),
                "project_id": ProjectId(credential.project_id),
                "principal_id": PrincipalId(credential.created_by),
                "provider": "flow",
                "generation": credential.generation,
                "expires_at": context.expires_at.timestamp(),
            }))
            .execute(&mut *transaction)
            .await?;
        }
        sqlx::query("UPDATE flow_developer_credentials SET last_used_at = now() WHERE id = $1")
            .bind(credential.credential_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "INSERT INTO audit_events
                (organization_id, principal_id, request_id, action, resource,
                 decision, reason, metadata)
             VALUES ($1, $2, $3, 'realtime:RevokeAccessContext', $4,
                     'allow', 'developer_credential_scope', $5)",
        )
        .bind(credential.organization_id)
        .bind(credential.created_by)
        .bind(Uuid::now_v7().to_string())
        .bind(format!(
            "hc:org:{}:realtime/service/{}",
            credential.organization_id, credential.service_instance_id
        ))
        .bind(serde_json::json!({
            "authentication": {
                "actor": "flow_developer_credential",
                "credential_id": credential.credential_id,
            },
            "context_id": context_id,
            "service_instance_id": ServiceInstanceId(credential.service_instance_id),
            "context_principal_id": context
                .as_ref()
                .map(|context| PrincipalId(context.principal_id)),
            "revoked_now": changed,
        }))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(Some(changed))
    }

    pub async fn revoke_flow_access_context(
        &self,
        organization_id: OrganizationId,
        service_instance_id: ServiceInstanceId,
        context_id: Uuid,
        principal_id: PrincipalId,
    ) -> Result<bool, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let row = sqlx::query_as::<_, FlowAccessContextRevocationRow>(
            "SELECT c.expires_at, c.revoked_at, s.project_id, s.generation
             FROM flow_access_contexts c
             JOIN service_instances s ON s.id = c.service_instance_id
             WHERE c.context_id = $1 AND c.organization_id = $2
               AND c.service_instance_id = $3 AND s.provider = 'flow'
             FOR UPDATE OF c",
        )
        .bind(context_id)
        .bind(organization_id.0)
        .bind(service_instance_id.0)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(row) = row else {
            transaction.commit().await?;
            return Ok(false);
        };
        if row.revoked_at.is_some() {
            transaction.commit().await?;
            return Ok(false);
        }
        sqlx::query("UPDATE flow_access_contexts SET revoked_at = now() WHERE context_id = $1")
            .bind(context_id)
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
             VALUES ($1, 'principal-context.revoke', $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(context_id)
        .bind(serde_json::json!({
            "context_id": context_id,
            "service_instance_id": service_instance_id,
            "organization_id": organization_id,
            "project_id": ProjectId(row.project_id),
            "principal_id": principal_id,
            "provider": "flow",
            "generation": row.generation,
            "expires_at": row.expires_at.timestamp(),
        }))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(true)
    }

    pub async fn create_service_instance(
        &self,
        organization_id: OrganizationId,
        project_id: ProjectId,
        principal_id: PrincipalId,
        provider: &str,
        name: &str,
        spec: Value,
    ) -> Result<ServiceInstance, StoreError> {
        self.create_service_instance_with_id(
            organization_id,
            project_id,
            principal_id,
            provider,
            name,
            spec,
            ServiceInstanceId::new(),
        )
        .await
    }

    /// Records the human allocation to charge for a workload-created service.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_service_instance_for_user(
        &self,
        organization_id: OrganizationId,
        project_id: ProjectId,
        principal_id: PrincipalId,
        provider: &str,
        name: &str,
        spec: Value,
        quota_user_id: Option<UserId>,
    ) -> Result<ServiceInstance, StoreError> {
        self.create_service_instance_with_id_for_user(
            organization_id,
            project_id,
            principal_id,
            provider,
            name,
            spec,
            ServiceInstanceId::new(),
            Some(quota_user_id),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_flash_service_waiting(
        &self,
        organization_id: OrganizationId,
        project_id: ProjectId,
        principal_id: PrincipalId,
        name: &str,
        spec: Value,
        quota_user_id: Option<UserId>,
        wait: FlashCapacityWaitOptions,
    ) -> Result<ServiceInstance, StoreError> {
        self.create_service_instance_with_id_for_user(
            organization_id,
            project_id,
            principal_id,
            "flash",
            name,
            spec,
            ServiceInstanceId::new(),
            Some(quota_user_id),
            Some(wait),
        )
        .await
    }

    /// The backup restore request reserves this ID before retrying creation.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_service_instance_with_id(
        &self,
        organization_id: OrganizationId,
        project_id: ProjectId,
        principal_id: PrincipalId,
        provider: &str,
        name: &str,
        spec: Value,
        id: ServiceInstanceId,
    ) -> Result<ServiceInstance, StoreError> {
        self.create_service_instance_with_id_for_user(
            organization_id,
            project_id,
            principal_id,
            provider,
            name,
            spec,
            id,
            None,
            None,
        )
        .await
    }

    /// A restore reserves its identifier in advance, but is charged to the
    /// requesting user (or the owner of the requesting workload).
    #[allow(clippy::too_many_arguments)]
    pub async fn restore_service_instance_for_user(
        &self,
        organization_id: OrganizationId,
        project_id: ProjectId,
        principal_id: PrincipalId,
        provider: &str,
        name: &str,
        spec: Value,
        id: ServiceInstanceId,
        quota_user_id: Option<UserId>,
    ) -> Result<ServiceInstance, StoreError> {
        self.create_service_instance_with_id_for_user(
            organization_id,
            project_id,
            principal_id,
            provider,
            name,
            spec,
            id,
            Some(quota_user_id),
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_service_instance_with_id_for_user(
        &self,
        organization_id: OrganizationId,
        project_id: ProjectId,
        principal_id: PrincipalId,
        provider: &str,
        name: &str,
        spec: Value,
        id: ServiceInstanceId,
        requested_quota_user_id: Option<Option<UserId>>,
        capacity_wait: Option<FlashCapacityWaitOptions>,
    ) -> Result<ServiceInstance, StoreError> {
        let mut transaction = self.pool.begin().await?;
        lock_tenant_allocations(&mut transaction, organization_id).await?;
        if let Some(row) = sqlx::query_as::<_, ServiceRow>(
            "SELECT id, organization_id, project_id, provider, name, generation, state, spec, status, created_at, updated_at FROM service_instances WHERE id=$1"
        ).bind(id.0).fetch_optional(&mut *transaction).await? {
            if row.organization_id != organization_id.0 || row.provider != provider {
                return Err(StoreError::Conflict);
            }
            transaction.commit().await?;
            return ServiceInstance::try_from(row);
        }
        let principal_quota_user_id = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT COALESCE(user_id, quota_user_id) FROM principals
             WHERE id = $1 AND organization_id = $2 AND enabled = true",
        )
        .bind(principal_id.0)
        .bind(organization_id.0)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::NotFound)?;
        let quota_user_id =
            requested_quota_user_id.map_or(principal_quota_user_id, |value| value.map(|id| id.0));
        if let Some(user_id) = quota_user_id {
            let member: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM organization_memberships WHERE organization_id = $1 AND user_id = $2)",
            ).bind(organization_id.0).bind(user_id).fetch_one(&mut *transaction).await?;
            if !member {
                return Err(StoreError::NotFound);
            }
        }
        if quota_user_id.is_none() && matches!(provider, "flow" | "flash" | "syouyu") {
            let has_member_limits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM organization_member_resource_quotas WHERE organization_id = $1)",
            ).bind(organization_id.0).fetch_one(&mut *transaction).await?;
            if has_member_limits {
                return Err(StoreError::RequestRejected(
                    "a service account must have an allocation owner before creating resources"
                        .into(),
                ));
            }
        }
        if provider == "flash"
            && let Some(backup) = spec.get("restore_from_backup_id").and_then(Value::as_str)
        {
            let usable: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM flash_backups WHERE id::text=$1 AND organization_id=$2 AND phase='ready' AND NOT delete_requested)")
                .bind(backup).bind(organization_id.0).fetch_one(&mut *transaction).await?;
            if !usable {
                return Err(StoreError::Conflict);
            }
        }
        let prepared = match provider {
            "flow" => {
                lock_tenant_allocations(&mut transaction, organization_id).await?;
                let quota =
                    resource_quota_in_transaction(&mut transaction, organization_id).await?;
                prepare_flow_spec(&mut transaction, organization_id, None, spec, &quota).await
            }
            "flash" => {
                lock_tenant_allocations(&mut transaction, organization_id).await?;
                lock_flash_allocations(&mut transaction).await?;
                let quota =
                    resource_quota_in_transaction(&mut transaction, organization_id).await?;
                prepare_flash_spec(
                    &mut transaction,
                    organization_id,
                    principal_id,
                    None,
                    None,
                    spec,
                    &quota,
                )
                .await
            }
            "syouyu" => {
                lock_tenant_allocations(&mut transaction, organization_id).await?;
                lock_syouyu_bucket_names(&mut transaction).await?;
                let quota =
                    resource_quota_in_transaction(&mut transaction, organization_id).await?;
                prepare_syouyu_spec(&mut transaction, organization_id, None, spec, &quota).await
            }
            "vpc" => {
                lock_tenant_allocations(&mut transaction, organization_id).await?;
                prepare_vpc_spec(
                    &mut transaction,
                    organization_id,
                    project_id,
                    id,
                    spec,
                    true,
                )
                .await
            }
            _ => Ok(spec),
        };
        let mut spec = match prepared {
            Ok(spec) => spec,
            Err(error) => {
                transaction.rollback().await?;
                return Err(error);
            }
        };
        organizations::validate_cloud_organization_allocation(
            &mut transaction,
            organization_id,
            None,
            provider,
            &spec,
            false,
        )
        .await?;
        if let Some(user_id) = quota_user_id {
            let organization_limits =
                resource_quota_in_transaction(&mut transaction, organization_id).await?;
            organizations::validate_member_allocation(
                &mut transaction,
                organization_id,
                UserId(user_id),
                None,
                provider,
                &spec,
                &organization_limits,
                false,
            )
            .await?;
        }
        if provider == "flash" {
            validate_vpc_attachment(
                &mut transaction,
                organization_id,
                project_id,
                id,
                &spec,
                true,
            )
            .await?;
        }
        if capacity_wait.is_some() {
            spec["stopped"] = Value::Bool(true);
        }
        let row = sqlx::query_as::<_, ServiceRow>(
            "INSERT INTO service_instances
                (id, organization_id, project_id, provider, name, state, spec, quota_user_id)
             SELECT $1, $2, p.id, $4, $5, 'provisioning', $6, $7
             FROM projects p
             WHERE p.id = $3 AND p.organization_id = $2
             RETURNING id, organization_id, project_id, provider, name,
                       generation, state, spec, status, created_at, updated_at",
        )
        .bind(id.0)
        .bind(organization_id.0)
        .bind(project_id.0)
        .bind(provider)
        .bind(name)
        .bind(spec.clone())
        .bind(quota_user_id)
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::NotFound)?;
        sqlx::query(
            "INSERT INTO service_quota_owners (service_instance_id, organization_id, user_id)
             VALUES ($1, $2, $3)",
        )
        .bind(id.0)
        .bind(organization_id.0)
        .bind(quota_user_id)
        .execute(&mut *transaction)
        .await?;
        if provider == "flash" {
            replace_flash_gpu_service_request(
                &mut transaction,
                id,
                organization_id,
                principal_id,
                &spec,
            )
            .await?;
        }
        sqlx::query(
            "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
             VALUES ($1, 'service-instance.reconcile', $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(id.0)
        .bind(serde_json::json!({
            "service_instance_id": id,
            "organization_id": organization_id,
            "project_id": project_id,
            "principal_id": principal_id,
            "provider": provider,
            "generation": 1,
        }))
        .execute(&mut *transaction)
        .await?;
        let wait = match capacity_wait {
            Some(options) => Some(
                flash_capacity_waits::enqueue(&mut transaction, &row, principal_id, options, true)
                    .await?,
            ),
            None => None,
        };
        let mut instance = ServiceInstance::try_from(row)?;
        if let Some(wait) = wait {
            wait.attach(&mut instance)?;
        }
        transaction.commit().await?;
        Ok(instance)
    }

    pub async fn update_service_instance(
        &self,
        organization_id: OrganizationId,
        id: ServiceInstanceId,
        provider: &str,
        principal_id: PrincipalId,
        name: &str,
        spec: Value,
    ) -> Result<ServiceInstance, StoreError> {
        self.update_service_instance_in_project(
            organization_id,
            id,
            provider,
            principal_id,
            None,
            name,
            spec,
        )
        .await
    }

    /// Replacement update, optionally moving a Flash service within its tenant.
    /// Project, specification, quota reservation and outbox change atomically.
    #[allow(clippy::too_many_arguments)]
    pub async fn update_service_instance_in_project(
        &self,
        organization_id: OrganizationId,
        id: ServiceInstanceId,
        provider: &str,
        principal_id: PrincipalId,
        requested_project: Option<ProjectId>,
        name: &str,
        spec: Value,
    ) -> Result<ServiceInstance, StoreError> {
        self.update_service_instance_checked(
            organization_id,
            id,
            provider,
            principal_id,
            requested_project,
            name,
            spec,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_service_instance_checked(
        &self,
        organization_id: OrganizationId,
        id: ServiceInstanceId,
        provider: &str,
        principal_id: PrincipalId,
        requested_project: Option<ProjectId>,
        name: &str,
        spec: Value,
        expected_generation: Option<i64>,
    ) -> Result<ServiceInstance, StoreError> {
        self.update_service_instance_with_capacity_wait(
            organization_id,
            id,
            provider,
            principal_id,
            requested_project,
            name,
            spec,
            expected_generation,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_service_instance_with_capacity_wait(
        &self,
        organization_id: OrganizationId,
        id: ServiceInstanceId,
        provider: &str,
        principal_id: PrincipalId,
        requested_project: Option<ProjectId>,
        name: &str,
        spec: Value,
        expected_generation: Option<i64>,
        capacity_wait: Option<FlashCapacityWaitOptions>,
    ) -> Result<ServiceInstance, StoreError> {
        if requested_project.is_some() && provider != "flash" {
            return Err(StoreError::RequestRejected(
                "project updates are supported for Flash services only".into(),
            ));
        }
        let mut transaction = self.pool.begin().await?;
        if matches!(provider, "flow" | "flash" | "syouyu" | "vpc") {
            lock_tenant_allocations(&mut transaction, organization_id).await?;
        }
        if provider == "flash" {
            lock_flash_allocations(&mut transaction).await?;
        }
        if provider == "syouyu" {
            lock_syouyu_bucket_names(&mut transaction).await?;
        }
        let existing = sqlx::query_as::<_, ServiceRow>(
            "SELECT id, organization_id, project_id, provider, name, generation,
                    state, spec, status, created_at, updated_at
             FROM service_instances
             WHERE id = $1 AND organization_id = $2 AND provider = $3
             FOR UPDATE",
        )
        .bind(id.0)
        .bind(organization_id.0)
        .bind(provider)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(existing) = existing else {
            transaction.rollback().await?;
            return Err(StoreError::NotFound);
        };
        let quota_user_id = sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT quota_user_id FROM service_instances WHERE id = $1 AND organization_id = $2",
        )
        .bind(id.0)
        .bind(organization_id.0)
        .fetch_one(&mut *transaction)
        .await?;
        if expected_generation.is_some_and(|g| g != existing.generation) {
            return Err(StoreError::Conflict);
        }
        if existing.state == "deleting" {
            transaction.rollback().await?;
            return Err(StoreError::Conflict);
        }
        let project_id = requested_project.unwrap_or(ProjectId(existing.project_id));
        if project_id.0 != existing.project_id {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM projects WHERE id = $1 AND organization_id = $2)",
            )
            .bind(project_id.0)
            .bind(organization_id.0)
            .fetch_one(&mut *transaction)
            .await?;
            if !exists {
                return Err(StoreError::NotFound);
            }
        }
        let prepared = match provider {
            "flow" => {
                let quota =
                    resource_quota_in_transaction(&mut transaction, organization_id).await?;
                prepare_flow_spec(&mut transaction, organization_id, Some(id), spec, &quota).await
            }
            "flash" => {
                let quota =
                    resource_quota_in_transaction(&mut transaction, organization_id).await?;
                prepare_flash_spec(
                    &mut transaction,
                    organization_id,
                    principal_id,
                    Some(id),
                    Some(&existing.spec),
                    spec,
                    &quota,
                )
                .await
            }
            "syouyu" => {
                let quota =
                    resource_quota_in_transaction(&mut transaction, organization_id).await?;
                prepare_syouyu_spec(&mut transaction, organization_id, Some(id), spec, &quota).await
            }
            "vpc" => {
                prepare_vpc_spec(
                    &mut transaction,
                    organization_id,
                    ProjectId(existing.project_id),
                    id,
                    spec,
                    false,
                )
                .await
            }
            _ => Ok(spec),
        };
        let mut spec = match prepared {
            Ok(spec) => spec,
            Err(error) => {
                transaction.rollback().await?;
                return Err(error);
            }
        };
        let starting_flash = provider == "flash"
            && existing.spec.get("stopped").and_then(Value::as_bool) == Some(true)
            && spec.get("stopped").and_then(Value::as_bool) != Some(true);
        organizations::validate_cloud_organization_allocation(
            &mut transaction,
            organization_id,
            Some(id),
            provider,
            &spec,
            !starting_flash,
        )
        .await?;
        if let Some(user_id) = quota_user_id {
            let organization_limits =
                resource_quota_in_transaction(&mut transaction, organization_id).await?;
            organizations::validate_member_allocation(
                &mut transaction,
                organization_id,
                UserId(user_id),
                Some(id),
                provider,
                &spec,
                &organization_limits,
                !starting_flash,
            )
            .await?;
        }
        if provider == "flash" {
            validate_flash_disk_update(&existing.spec, &existing.status, &spec)?;
            validate_vpc_attachment(
                &mut transaction,
                organization_id,
                project_id,
                id,
                &spec,
                true,
            )
            .await?;
        }
        let capacity_wait = capacity_wait.filter(|_| starting_flash);
        if let Some(options) = capacity_wait {
            spec["stopped"] = Value::Bool(true);
            if existing.name == name && existing.project_id == project_id.0 && existing.spec == spec
            {
                let wait = flash_capacity_waits::enqueue(
                    &mut transaction,
                    &existing,
                    principal_id,
                    options,
                    false,
                )
                .await?;
                let mut instance = ServiceInstance::try_from(existing)?;
                wait.attach(&mut instance)?;
                transaction.commit().await?;
                return Ok(instance);
            }
        }
        // Gateway access is a control-plane setting. Changing only this flag
        // must not create a new workload generation or restart a container.
        if provider == "flash" && existing.name == name && existing.project_id == project_id.0 {
            let mut current: FlashSpec = serde_json::from_value(existing.spec.clone())?;
            let desired: FlashSpec = serde_json::from_value(spec.clone())?;
            let ssh_changed = current.ssh_enabled != desired.ssh_enabled;
            current.ssh_enabled = desired.ssh_enabled;
            if ssh_changed && desired.ssh_enabled.is_some() && current == desired {
                let row = sqlx::query_as::<_, ServiceRow>(
                    "UPDATE service_instances SET spec = jsonb_set(spec, '{ssh_enabled}', to_jsonb($4::boolean)), updated_at = now()
                     WHERE id = $1 AND organization_id = $2 AND provider = $3
                     RETURNING id, organization_id, project_id, provider, name, generation,
                               state, spec, status, created_at, updated_at",
                )
                .bind(id.0)
                .bind(organization_id.0)
                .bind(provider)
                .bind(desired.ssh_enabled)
                .fetch_one(&mut *transaction)
                .await?;
                transaction.commit().await?;
                return ServiceInstance::try_from(row);
            }
        }
        if provider == "flash"
            && (existing.spec.get("task_role") != spec.get("task_role")
                || project_id.0 != existing.project_id
                || spec.get("stopped").and_then(Value::as_bool) == Some(true))
        {
            sqlx::query("DELETE FROM workload_access_tokens WHERE service_instance_id=$1")
                .bind(id.0)
                .execute(&mut *transaction)
                .await?;
        }
        let generation = existing
            .generation
            .checked_add(1)
            .ok_or(StoreError::Invariant("service generation overflow"))?;
        let row = sqlx::query_as::<_, ServiceRow>(
            "UPDATE service_instances
             SET name = $4, spec = $5, generation = $6, project_id = $7, state = 'updating',
                 status = '{}'::jsonb, updated_at = now()
             WHERE id = $1 AND organization_id = $2 AND provider = $3
             RETURNING id, organization_id, project_id, provider, name, generation,
                       state, spec, status, created_at, updated_at",
        )
        .bind(id.0)
        .bind(organization_id.0)
        .bind(provider)
        .bind(name)
        .bind(spec)
        .bind(generation)
        .bind(project_id.0)
        .fetch_one(&mut *transaction)
        .await?;
        if provider == "flash" {
            replace_flash_gpu_service_request(
                &mut transaction,
                id,
                organization_id,
                principal_id,
                &row.spec,
            )
            .await?;
        }
        sqlx::query(
            "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
             VALUES ($1, 'service-instance.reconcile', $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(id.0)
        .bind(serde_json::json!({
            "service_instance_id": id,
            "organization_id": organization_id,
            "project_id": project_id,
            "principal_id": principal_id,
            "provider": provider,
            "generation": generation,
        }))
        .execute(&mut *transaction)
        .await?;
        let mut wait = None;
        if provider == "flash" {
            if let Some(options) = capacity_wait {
                wait = Some(
                    flash_capacity_waits::enqueue(
                        &mut transaction,
                        &row,
                        principal_id,
                        options,
                        false,
                    )
                    .await?,
                );
            } else {
                flash_capacity_waits::supersede(&mut transaction, id, row.spec["stopped"] == true)
                    .await?;
            }
        }
        let mut instance = ServiceInstance::try_from(row)?;
        if let Some(wait) = wait {
            wait.attach(&mut instance)?;
        }
        transaction.commit().await?;
        Ok(instance)
    }

    /// Toggle execution without replacing configuration or deleting storage.
    /// The row lock prevents a concurrent edit from being overwritten by a
    /// read/modify/write performed in the API handler. Repeated calls are inert.
    pub async fn set_flash_service_stopped(
        &self,
        organization_id: OrganizationId,
        id: ServiceInstanceId,
        principal_id: PrincipalId,
        stopped: bool,
    ) -> Result<ServiceInstance, StoreError> {
        let mut transaction = self.pool.begin().await?;
        let existing =
            flash_capacity_waits::lock_service(&mut transaction, organization_id, id).await?;
        if existing.state == "deleting" {
            return Err(StoreError::Conflict);
        }
        if stopped || existing.spec["stopped"] == true {
            flash_capacity_waits::supersede(&mut transaction, id, stopped).await?;
        }
        let row =
            Self::change_flash_execution(&mut transaction, existing, principal_id, stopped).await?;
        transaction.commit().await?;
        ServiceInstance::try_from(row)
    }

    async fn change_flash_execution(
        transaction: &mut Transaction<'_, Postgres>,
        existing: ServiceRow,
        principal_id: PrincipalId,
        stopped: bool,
    ) -> Result<ServiceRow, StoreError> {
        let organization_id = OrganizationId(existing.organization_id);
        let id = ServiceInstanceId(existing.id);
        let current: FlashSpec = serde_json::from_value(existing.spec.clone())?;
        if current.stopped == stopped {
            return Ok(existing);
        }
        let mut spec = existing.spec.clone();
        let object = spec
            .as_object_mut()
            .ok_or(StoreError::Invariant("invalid Flash spec"))?;
        if stopped {
            object.insert("stopped".into(), Value::Bool(true));
        } else {
            object.remove("stopped");
        }
        if !stopped {
            // A stop is always permitted, including after a quota/access
            // reduction. Starting must pass the current allocation and GPU
            // access checks; stopped services retain their quota reservation.
            let quota = resource_quota_in_transaction(transaction, organization_id).await?;
            spec = prepare_flash_spec(
                transaction,
                organization_id,
                principal_id,
                Some(id),
                Some(&existing.spec),
                spec,
                &quota,
            )
            .await?;
            organizations::validate_cloud_organization_allocation(
                transaction,
                organization_id,
                Some(id),
                "flash",
                &spec,
                false,
            )
            .await?;
            let quota_user_id = sqlx::query_scalar::<_, Option<Uuid>>(
                "SELECT quota_user_id FROM service_instances WHERE id = $1 AND organization_id = $2",
            ).bind(id.0).bind(organization_id.0).fetch_one(&mut **transaction).await?;
            if let Some(user_id) = quota_user_id {
                organizations::validate_member_allocation(
                    transaction,
                    organization_id,
                    UserId(user_id),
                    Some(id),
                    "flash",
                    &spec,
                    &quota,
                    false,
                )
                .await?;
            }
            validate_vpc_attachment(
                transaction,
                organization_id,
                ProjectId(existing.project_id),
                id,
                &spec,
                true,
            )
            .await?;
        }
        if stopped {
            sqlx::query("DELETE FROM workload_access_tokens WHERE service_instance_id=$1")
                .bind(id.0)
                .execute(&mut **transaction)
                .await?;
        }
        let generation = existing
            .generation
            .checked_add(1)
            .ok_or(StoreError::Invariant("service generation overflow"))?;
        let row = sqlx::query_as::<_, ServiceRow>(
            "UPDATE service_instances SET spec = $3, generation = $4,
                 state = 'updating', status = '{}'::jsonb, updated_at = now()
             WHERE id = $1 AND organization_id = $2 AND provider = 'flash'
             RETURNING id, organization_id, project_id, provider, name, generation,
                       state, spec, status, created_at, updated_at",
        )
        .bind(id.0)
        .bind(organization_id.0)
        .bind(spec)
        .bind(generation)
        .fetch_one(&mut **transaction)
        .await?;
        if !stopped {
            replace_flash_gpu_service_request(
                transaction,
                id,
                organization_id,
                principal_id,
                &row.spec,
            )
            .await?;
        }
        sqlx::query(
            "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
             VALUES ($1, 'service-instance.reconcile', $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(id.0)
        .bind(serde_json::json!({
            "service_instance_id": id, "organization_id": organization_id,
            "project_id": ProjectId(existing.project_id), "principal_id": principal_id,
            "provider": "flash", "generation": generation,
        }))
        .execute(&mut **transaction)
        .await?;
        Ok(row)
    }

    pub async fn begin_delete_service_instance(
        &self,
        organization_id: OrganizationId,
        id: ServiceInstanceId,
        provider: &str,
        principal_id: PrincipalId,
    ) -> Result<ServiceInstance, StoreError> {
        let mut transaction = self.pool.begin().await?;
        // Serialize attach, group changes and delete with service mutations.
        lock_tenant_allocations(&mut transaction, organization_id).await?;
        if provider == "vpc" {
            let in_use: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM service_instances WHERE organization_id = $1
                 AND provider = 'flash' AND spec #>> '{network,vpc_id}' = $2)",
            )
            .bind(organization_id.0)
            .bind(id.to_string())
            .fetch_one(&mut *transaction)
            .await?;
            if in_use {
                return Err(StoreError::RequestRejected(
                    "VPC is still attached to Flash services; detach or delete them first".into(),
                ));
            }
        }
        let existing = sqlx::query_as::<_, ServiceRow>(
            "SELECT id, organization_id, project_id, provider, name, generation,
                    state, spec, status, created_at, updated_at
             FROM service_instances
             WHERE id = $1 AND organization_id = $2 AND provider = $3
             FOR UPDATE",
        )
        .bind(id.0)
        .bind(organization_id.0)
        .bind(provider)
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(existing) = existing else {
            transaction.rollback().await?;
            return Err(StoreError::NotFound);
        };
        if existing.state == "deleting" {
            transaction.commit().await?;
            return ServiceInstance::try_from(existing);
        }
        let generation = existing
            .generation
            .checked_add(1)
            .ok_or(StoreError::Invariant("service generation overflow"))?;
        let row = sqlx::query_as::<_, ServiceRow>(
            "UPDATE service_instances
             SET generation = $4, state = 'deleting', status = '{}'::jsonb,
                 updated_at = now()
             WHERE id = $1 AND organization_id = $2 AND provider = $3
             RETURNING id, organization_id, project_id, provider, name, generation,
                       state, spec, status, created_at, updated_at",
        )
        .bind(id.0)
        .bind(organization_id.0)
        .bind(provider)
        .bind(generation)
        .fetch_one(&mut *transaction)
        .await?;
        sqlx::query(
            "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
             VALUES ($1, 'service-instance.delete', $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(id.0)
        .bind(serde_json::json!({
            "service_instance_id": id,
            "organization_id": organization_id,
            "project_id": ProjectId(existing.project_id),
            "principal_id": principal_id,
            "provider": provider,
            "generation": generation,
        }))
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        ServiceInstance::try_from(row)
    }

    pub async fn complete_delete_service_instance(
        &self,
        id: ServiceInstanceId,
        provider: &str,
        generation: i64,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            "DELETE FROM service_instances
             WHERE id = $1 AND generation = $2 AND provider = $3
               AND state = 'deleting'",
        )
        .bind(id.0)
        .bind(generation)
        .bind(provider)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn service_instance(
        &self,
        id: ServiceInstanceId,
    ) -> Result<Option<ServiceInstance>, StoreError> {
        sqlx::query_as::<_, ServiceRow>(
            "SELECT id, organization_id, project_id, provider, name, generation,
                    state, spec, status, created_at, updated_at
             FROM service_instances WHERE id = $1",
        )
        .bind(id.0)
        .fetch_optional(&self.pool)
        .await?
        .map(ServiceInstance::try_from)
        .transpose()
    }

    pub async fn service_instances_by_ids(
        &self,
        organization_id: OrganizationId,
        ids: &[Uuid],
    ) -> Result<Vec<ServiceInstance>, StoreError> {
        sqlx::query_as::<_, ServiceRow>(
            "SELECT id, organization_id, project_id, provider, name, generation,
                    state, spec, status, created_at, updated_at
             FROM service_instances WHERE organization_id = $1 AND id = ANY($2)",
        )
        .bind(organization_id.0)
        .bind(ids)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(ServiceInstance::try_from)
        .collect()
    }

    pub async fn mark_service_instance_ready(
        &self,
        id: ServiceInstanceId,
        provider: &str,
        generation: i64,
        operation_id: Uuid,
        provider_status: Value,
    ) -> Result<bool, StoreError> {
        let status = serde_json::json!({
            "operation_id": operation_id,
            "status": provider_status,
        });
        let result = sqlx::query(
            "UPDATE service_instances
             SET state = 'ready', status = $4, updated_at = now()
             WHERE id = $1 AND generation = $2 AND provider = $3",
        )
        .bind(id.0)
        .bind(generation)
        .bind(provider)
        .bind(status)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn mark_service_instance_error(
        &self,
        id: ServiceInstanceId,
        provider: &str,
        generation: i64,
        operation_id: Uuid,
        provider_status: Value,
    ) -> Result<bool, StoreError> {
        let status = serde_json::json!({
            "operation_id": operation_id,
            "status": provider_status,
        });
        let result = sqlx::query(
            "UPDATE service_instances
             SET state = 'error', status = $4, updated_at = now()
             WHERE id = $1 AND generation = $2 AND provider = $3",
        )
        .bind(id.0)
        .bind(generation)
        .bind(provider)
        .bind(status)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn claim_outbox_event(&self) -> Result<Option<OutboxEvent>, StoreError> {
        sqlx::query_as::<_, OutboxEvent>(
            "UPDATE outbox_events
             SET locked_at = now(), attempts = attempts + 1
             WHERE id = (
                 SELECT id
                 FROM outbox_events
                 WHERE delivered_at IS NULL
                   AND available_at <= now()
                   AND (locked_at IS NULL OR locked_at < now() - interval '2 minutes')
                 ORDER BY available_at, id
                 FOR UPDATE SKIP LOCKED
                 LIMIT 1
             )
             RETURNING id, topic, aggregate_id, payload, attempts",
        )
        .fetch_optional(&self.pool)
        .await
        .map_err(StoreError::from)
    }

    pub async fn mark_outbox_delivered(&self, id: Uuid) -> Result<(), StoreError> {
        sqlx::query(
            "UPDATE outbox_events
             SET delivered_at = now(), locked_at = NULL
             WHERE id = $1",
        )
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn retry_outbox_event(&self, id: Uuid, attempts: i32) -> Result<(), StoreError> {
        let delay_seconds =
            i64::from(2_i32.saturating_pow(u32::try_from(attempts.clamp(1, 8)).unwrap_or(8)))
                .min(300);
        sqlx::query(
            "UPDATE outbox_events
             SET locked_at = NULL,
                 available_at = now() + make_interval(secs => $2)
             WHERE id = $1 AND delivered_at IS NULL",
        )
        .bind(id)
        .bind(delay_seconds as f64)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn append_audit(&self, event: &AuditEvent<'_>) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO audit_events
                (organization_id, principal_id, user_id, request_id, source_ip,
                 action, resource, decision, reason, metadata)
             VALUES ($1, $2, $3, $4, $5::inet, $6, $7, $8, $9, $10)",
        )
        .bind(event.organization_id.map(|id| id.0))
        .bind(event.principal_id.map(|id| id.0))
        .bind(event.user_id.map(|id| id.0))
        .bind(event.request_id)
        .bind(event.source_ip)
        .bind(event.action)
        .bind(event.resource)
        .bind(event.decision)
        .bind(event.reason)
        .bind(&event.metadata)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_audit_events(
        &self,
        organization_id: OrganizationId,
        filter: &AuditEventFilter,
        limit: i64,
    ) -> Result<Vec<AuditEventRecord>, StoreError> {
        let mut query = QueryBuilder::new(
            "SELECT id, occurred_at, organization_id, principal_id, user_id,
                    request_id, host(source_ip) AS source_ip, action, resource,
                    decision, reason, metadata
             FROM audit_events
             WHERE organization_id = ",
        );
        query.push_bind(organization_id.0);
        if let Some(start) = filter.start_time {
            query.push(" AND occurred_at >= ").push_bind(start);
        }
        if let Some(end) = filter.end_time {
            query.push(" AND occurred_at < ").push_bind(end);
        }
        if let Some(action) = filter.action.as_deref() {
            query.push(" AND action = ").push_bind(action);
        }
        if let Some(decision) = filter.decision.as_deref() {
            query.push(" AND decision = ").push_bind(decision);
        }
        if let Some(principal_id) = filter.principal_id {
            query.push(" AND principal_id = ").push_bind(principal_id);
        }
        if let Some(resource) = filter.resource.as_deref() {
            query.push(" AND resource = ").push_bind(resource);
        }
        if let Some((time, id)) = filter.before {
            query
                .push(" AND (occurred_at, id) < (")
                .push_bind(time)
                .push(", ")
                .push_bind(id)
                .push(")");
        }
        query
            .push(" ORDER BY occurred_at DESC, id DESC LIMIT ")
            .push_bind(limit);
        query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(StoreError::from)
    }
}

fn parse_resource_quota(value: Value) -> Result<ResourceQuotaLimits, StoreError> {
    let limits: ResourceQuotaLimits = serde_json::from_value(value)?;
    validate_resource_quota(&limits)?;
    Ok(limits)
}

fn validate_resource_quota(limits: &ResourceQuotaLimits) -> Result<(), StoreError> {
    limits
        .validate()
        .map_err(|error| StoreError::RequestRejected(error.to_string()))
}

async fn lock_tenant_allocations(
    transaction: &mut Transaction<'_, Postgres>,
    organization_id: OrganizationId,
) -> Result<(), StoreError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock_shared(hashtextextended('heterocloud-quota-defaults', 0))",
    )
    .execute(&mut **transaction)
    .await?;
    // The account's organization membership is immutable after creation.
    // Lock the organization before the account, so two accounts cannot each
    // reserve the same remaining organization capacity concurrently.
    let cloud_organization = sqlx::query_scalar::<_, Uuid>(
        "SELECT organization_id FROM cloud_organization_accounts WHERE account_id = $1",
    )
    .bind(organization_id.0)
    .fetch_optional(&mut **transaction)
    .await?;
    if let Some(cloud_organization) = cloud_organization {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 2))")
            .bind(cloud_organization)
            .execute(&mut **transaction)
            .await?;
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 1))")
        .bind(organization_id.0)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

async fn resource_quota_in_transaction(
    transaction: &mut Transaction<'_, Postgres>,
    organization_id: OrganizationId,
) -> Result<ResourceQuotaLimits, StoreError> {
    let limits = sqlx::query_scalar::<_, Value>(
        "SELECT COALESCE(q.limits, d.limits)
         FROM organizations o
         CROSS JOIN resource_quota_defaults d
         LEFT JOIN organization_resource_quotas q ON q.organization_id = o.id
         WHERE o.id = $1 AND d.singleton = true",
    )
    .bind(organization_id.0)
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or(StoreError::NotFound)?;
    parse_resource_quota(limits)
}

async fn prepare_flow_spec(
    transaction: &mut Transaction<'_, Postgres>,
    organization_id: OrganizationId,
    excluded_service_id: Option<ServiceInstanceId>,
    spec: Value,
    quota: &ResourceQuotaLimits,
) -> Result<Value, StoreError> {
    let requested: FlowSpec = serde_json::from_value(spec)?;
    if requested.max_rooms > quota.flow.max_rooms_per_service {
        return Err(StoreError::RequestRejected(format!(
            "Flow room limit exceeded: {} requested, limit is {} per service",
            requested.max_rooms, quota.flow.max_rooms_per_service
        )));
    }
    if requested.max_participants > quota.flow.max_participants_per_service {
        return Err(StoreError::RequestRejected(format!(
            "Flow participant limit exceeded: {} requested, limit is {} per service",
            requested.max_participants, quota.flow.max_participants_per_service
        )));
    }
    if requested.rate_limit.requests_per_second > quota.flow.max_rate_limit_requests_per_second
        || requested.rate_limit.burst > quota.flow.max_rate_limit_burst
    {
        return Err(StoreError::RequestRejected(format!(
            "Flow API rate limit exceeds the tenant ceiling of {} RPS and {} burst",
            quota.flow.max_rate_limit_requests_per_second, quota.flow.max_rate_limit_burst
        )));
    }
    let rows = sqlx::query_as::<_, FlowAllocationRow>(
        "SELECT id, spec
         FROM service_instances
         WHERE organization_id = $1 AND provider = 'flow' AND state <> 'deleting'",
    )
    .bind(organization_id.0)
    .fetch_all(&mut **transaction)
    .await?;
    let mut services = 1_u64;
    let mut rooms = u64::from(requested.max_rooms);
    for row in rows {
        if excluded_service_id.is_some_and(|id| id.0 == row.id) {
            continue;
        }
        let stored: FlowSpec = serde_json::from_value(row.spec)?;
        services += 1;
        rooms = rooms.saturating_add(u64::from(stored.max_rooms));
    }
    if services > u64::from(quota.flow.max_services) {
        return Err(StoreError::RequestRejected(format!(
            "Flow service limit exceeded: {services} requested, limit is {}",
            quota.flow.max_services
        )));
    }
    if rooms > quota.flow.max_total_rooms {
        return Err(StoreError::RequestRejected(format!(
            "Flow tenant room limit exceeded: {rooms} requested, limit is {}",
            quota.flow.max_total_rooms
        )));
    }
    Ok(serde_json::to_value(requested)?)
}

async fn lock_syouyu_bucket_names(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), StoreError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('heterocloud-syouyu-bucket-names', 0))",
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn prepare_syouyu_spec(
    transaction: &mut Transaction<'_, Postgres>,
    organization_id: OrganizationId,
    excluded_service_id: Option<ServiceInstanceId>,
    spec: Value,
    quota: &ResourceQuotaLimits,
) -> Result<Value, StoreError> {
    let requested: SyouyuSpec = serde_json::from_value(spec)?;
    requested
        .validate()
        .map_err(|error| StoreError::RequestRejected(error.to_string()))?;
    if requested.quota_bytes > quota.syouyu.max_bytes_per_bucket {
        return Err(StoreError::RequestRejected(format!(
            "Syouyu bucket byte quota exceeded: {} requested, limit is {}",
            requested.quota_bytes, quota.syouyu.max_bytes_per_bucket
        )));
    }
    if requested.quota_objects > quota.syouyu.max_objects_per_bucket {
        return Err(StoreError::RequestRejected(format!(
            "Syouyu bucket object quota exceeded: {} requested, limit is {}",
            requested.quota_objects, quota.syouyu.max_objects_per_bucket
        )));
    }

    let name_owner = sqlx::query_scalar::<_, Uuid>(
        "SELECT id
         FROM service_instances
         WHERE provider = 'syouyu' AND spec->>'bucket_name' = $1
         LIMIT 1",
    )
    .bind(&requested.bucket_name)
    .fetch_optional(&mut **transaction)
    .await?;
    if name_owner.is_some_and(|id| excluded_service_id.is_none_or(|excluded| excluded.0 != id)) {
        return Err(StoreError::Conflict);
    }

    let rows = sqlx::query_as::<_, SyouyuAllocationRow>(
        "SELECT id, spec
         FROM service_instances
         WHERE organization_id = $1 AND provider = 'syouyu' AND state <> 'deleting'",
    )
    .bind(organization_id.0)
    .fetch_all(&mut **transaction)
    .await?;
    let mut buckets = 1_u64;
    let mut bytes = requested.quota_bytes;
    for row in rows {
        if excluded_service_id.is_some_and(|id| id.0 == row.id) {
            let stored: SyouyuSpec = serde_json::from_value(row.spec)?;
            if requested.bucket_name != stored.bucket_name || requested.region != stored.region {
                return Err(StoreError::RequestRejected(
                    "Syouyu bucket_name and region cannot be changed after creation".into(),
                ));
            }
            continue;
        }
        let stored: SyouyuSpec = serde_json::from_value(row.spec)?;
        buckets = buckets.saturating_add(1);
        bytes = bytes.saturating_add(stored.quota_bytes);
    }
    if buckets > u64::from(quota.syouyu.max_buckets) {
        return Err(StoreError::RequestRejected(format!(
            "Syouyu bucket limit exceeded: {buckets} requested, limit is {}",
            quota.syouyu.max_buckets
        )));
    }
    if bytes > quota.syouyu.max_total_bytes {
        return Err(StoreError::RequestRejected(format!(
            "Syouyu tenant byte quota exceeded: {bytes} requested, limit is {}",
            quota.syouyu.max_total_bytes
        )));
    }
    Ok(serde_json::to_value(requested)?)
}

async fn lock_flash_allocations(
    transaction: &mut Transaction<'_, Postgres>,
) -> Result<(), StoreError> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('heterocloud-flash-allocation', 0))",
    )
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn validate_gpu_device_config_fields(
    transaction: &mut Transaction<'_, Postgres>,
    config: &GpuDeviceConfig<'_>,
) -> Result<(), StoreError> {
    if config.management_id.is_empty()
        || config.management_id.len() > 512
        || config.management_id.trim() != config.management_id
        || config.management_id.chars().any(char::is_control)
    {
        return Err(StoreError::RequestRejected(
            "GPU management_id must be a trimmed, non-control string of at most 512 bytes".into(),
        ));
    }
    if !valid_flash_gpu_type(config.gpu_type) {
        return Err(StoreError::RequestRejected(
            "GPU gpu_type must be a lowercase DNS label of at most 63 bytes".into(),
        ));
    }
    if config.display_name.is_empty()
        || config.display_name.len() > 120
        || config.display_name.trim() != config.display_name
        || config.display_name.chars().any(char::is_control)
    {
        return Err(StoreError::RequestRejected(
            "GPU display_name must be a trimmed, non-control string of at most 120 bytes".into(),
        ));
    }
    if config.visibility == GpuVisibility::Open && !config.assigned_user_ids.is_empty() {
        return Err(StoreError::RequestRejected(
            "open GPUs cannot have private user assignments".into(),
        ));
    }
    if config.assigned_user_ids.len() > MAX_GPU_PRIVATE_ASSIGNMENTS {
        return Err(StoreError::RequestRejected(format!(
            "a GPU can have at most {MAX_GPU_PRIVATE_ASSIGNMENTS} private user assignments"
        )));
    }
    let unique_user_ids = config
        .assigned_user_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    if unique_user_ids.len() != config.assigned_user_ids.len() {
        return Err(StoreError::RequestRejected(
            "assigned_user_ids must not contain duplicates".into(),
        ));
    }
    if !unique_user_ids.is_empty() {
        let user_ids = unique_user_ids.iter().copied().collect::<Vec<_>>();
        let active_users = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM users WHERE id = ANY($1) AND status = 'active'",
        )
        .bind(&user_ids)
        .fetch_one(&mut **transaction)
        .await?;
        if usize::try_from(active_users).ok() != Some(user_ids.len()) {
            return Err(StoreError::RequestRejected(
                "assigned_user_ids must reference active users".into(),
            ));
        }
    }
    Ok(())
}

async fn replace_gpu_device_assignments(
    transaction: &mut Transaction<'_, Postgres>,
    gpu_device_id: Uuid,
    user_ids: &[Uuid],
) -> Result<(), StoreError> {
    let existing = sqlx::query_scalar::<_, Uuid>(
        "SELECT user_id FROM gpu_device_user_assignments
         WHERE gpu_device_id = $1 ORDER BY user_id",
    )
    .bind(gpu_device_id)
    .fetch_all(&mut **transaction)
    .await?;
    let mut requested = user_ids.to_vec();
    requested.sort_unstable();
    if existing == requested {
        return Ok(());
    }
    sqlx::query("DELETE FROM gpu_device_user_assignments WHERE gpu_device_id = $1")
        .bind(gpu_device_id)
        .execute(&mut **transaction)
        .await?;
    for user_id in requested {
        sqlx::query(
            "INSERT INTO gpu_device_user_assignments (gpu_device_id, user_id)
             VALUES ($1, $2)",
        )
        .bind(gpu_device_id)
        .bind(user_id)
        .execute(&mut **transaction)
        .await?;
    }
    sqlx::query("UPDATE gpu_devices SET updated_at = now() WHERE id = $1")
        .bind(gpu_device_id)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

async fn enqueue_flash_gpu_reconciles(
    transaction: &mut Transaction<'_, Postgres>,
    gpu_types: &BTreeSet<String>,
) -> Result<u64, StoreError> {
    if gpu_types.is_empty() {
        return Ok(0);
    }
    let gpu_types = gpu_types.iter().cloned().collect::<Vec<_>>();
    let rows = sqlx::query_as::<_, FlashGpuReconcileRow>(
        "SELECT s.id, s.organization_id, s.project_id, s.generation,
                (
                    SELECT p.id FROM principals p
                    WHERE p.id = c.requested_by_principal_id
                      AND p.organization_id = s.organization_id
                ) AS principal_id
         FROM flash_gpu_service_requests c
         JOIN service_instances s ON s.id = c.service_instance_id
         WHERE c.gpu_type = ANY($1) AND s.state <> 'deleting'
         ORDER BY s.id",
    )
    .bind(&gpu_types)
    .fetch_all(&mut **transaction)
    .await?;
    let mut enqueued = 0_u64;
    for row in rows {
        let Some(principal_id) = row.principal_id else {
            continue;
        };
        sqlx::query(
            "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
             VALUES ($1, 'service-instance.reconcile', $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(row.id)
        .bind(serde_json::json!({
            "service_instance_id": ServiceInstanceId(row.id),
            "organization_id": OrganizationId(row.organization_id),
            "project_id": ProjectId(row.project_id),
            "principal_id": PrincipalId(principal_id),
            "provider": "flash",
            "generation": row.generation,
        }))
        .execute(&mut **transaction)
        .await?;
        enqueued = enqueued.saturating_add(1);
    }
    Ok(enqueued)
}

async fn principal_user_id(
    transaction: &mut Transaction<'_, Postgres>,
    organization_id: OrganizationId,
    principal_id: PrincipalId,
) -> Result<Option<Uuid>, StoreError> {
    sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT p.user_id FROM principals p
         LEFT JOIN users u ON u.id = p.user_id
         WHERE p.id = $1 AND p.organization_id = $2 AND p.enabled = true
           AND (p.user_id IS NULL OR u.status = 'active')",
    )
    .bind(principal_id.0)
    .bind(organization_id.0)
    .fetch_optional(&mut **transaction)
    .await?
    .ok_or(StoreError::Invariant("authorized principal is missing"))
}

async fn validate_flash_gpu_access(
    transaction: &mut Transaction<'_, Postgres>,
    organization_id: OrganizationId,
    principal_id: PrincipalId,
    requested: &FlashSpec,
) -> Result<(), StoreError> {
    let Some(gpu_type) = requested.gpu_type.as_deref() else {
        return Ok(());
    };
    let user_id = principal_user_id(transaction, organization_id, principal_id).await?;
    let accessible_devices = sqlx::query_scalar::<_, i64>(
        "SELECT count(*)
         FROM gpu_devices d
         WHERE d.gpu_type = $1
           AND (
               d.visibility = 'open'
               OR ($2::uuid IS NOT NULL AND EXISTS (
                   SELECT 1 FROM gpu_device_user_assignments a
                   WHERE a.gpu_device_id = d.id AND a.user_id = $2
               ))
           )",
    )
    .bind(gpu_type)
    .bind(user_id)
    .fetch_one(&mut **transaction)
    .await?;
    if accessible_devices == 0 {
        return Err(StoreError::RequestRejected(format!(
            "GPU type {gpu_type} does not exist or is not accessible to the authenticated principal"
        )));
    }
    Ok(())
}

async fn replace_flash_gpu_service_request(
    transaction: &mut Transaction<'_, Postgres>,
    service_instance_id: ServiceInstanceId,
    organization_id: OrganizationId,
    principal_id: PrincipalId,
    spec: &Value,
) -> Result<(), StoreError> {
    let requested: FlashSpec = serde_json::from_value(spec.clone())?;
    let Some(gpu_type) = requested.gpu_type.as_deref() else {
        sqlx::query("DELETE FROM flash_gpu_service_requests WHERE service_instance_id = $1")
            .bind(service_instance_id.0)
            .execute(&mut **transaction)
            .await?;
        return Ok(());
    };
    let user_id = principal_user_id(transaction, organization_id, principal_id).await?;
    sqlx::query(
        "INSERT INTO flash_gpu_service_requests
            (service_instance_id, gpu_type,
             requested_by_principal_id, requested_by_user_id)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (service_instance_id) DO UPDATE
         SET gpu_type = EXCLUDED.gpu_type,
             requested_by_principal_id = EXCLUDED.requested_by_principal_id,
             requested_by_user_id = EXCLUDED.requested_by_user_id,
             updated_at = now()",
    )
    .bind(service_instance_id.0)
    .bind(gpu_type)
    .bind(principal_id.0)
    .bind(user_id)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Validate all references within the same transaction as the desired state write.
async fn validate_vpc_attachment(
    tx: &mut Transaction<'_, Postgres>,
    org: OrganizationId,
    project: ProjectId,
    id: ServiceInstanceId,
    spec: &Value,
    lock: bool,
) -> Result<(), StoreError> {
    let flash: FlashSpec = serde_json::from_value(spec.clone())
        .map_err(|e| StoreError::RequestRejected(e.to_string()))?;
    let Some(network) = &flash.network else {
        return Ok(());
    };
    let query = if lock {
        "SELECT spec, state FROM service_instances WHERE id = $1 AND organization_id = $2
         AND project_id = $3 AND provider = 'vpc' FOR SHARE"
    } else {
        "SELECT spec, state FROM service_instances WHERE id = $1 AND organization_id = $2
         AND project_id = $3 AND provider = 'vpc'"
    };
    let row: Option<(Value, String)> = sqlx::query_as(query)
        .bind(network.vpc_id)
        .bind(org.0)
        .bind(project.0)
        .fetch_optional(&mut **tx)
        .await?;
    let Some((vpc_spec, state)) = row else {
        return Err(StoreError::RequestRejected(
            "VPC must belong to this organization and project".into(),
        ));
    };
    if state == "deleting" {
        return Err(StoreError::Conflict);
    }
    let vpc: VpcSpec = serde_json::from_value(vpc_spec)
        .map_err(|_| StoreError::Invariant("invalid VPC specification"))?;
    if vpc.region != flash.region
        || network
            .security_groups
            .iter()
            .any(|g| !vpc.security_groups.contains(g))
    {
        return Err(StoreError::RequestRejected(
            "VPC region and security groups must match the attachment".into(),
        ));
    }
    let private_name = network
        .private_name
        .clone()
        .unwrap_or_else(|| format!("f-{}", id.0.simple()));
    let duplicate: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM service_instances WHERE organization_id = $1
         AND provider = 'flash' AND id <> $2 AND spec #>> '{network,vpc_id}' = $3
         AND COALESCE(spec #>> '{network,private_name}', 'f-' || replace(id::text, '-', '')) = $4)",
    )
    .bind(org.0)
    .bind(id.0)
    .bind(network.vpc_id.to_string())
    .bind(private_name)
    .fetch_one(&mut **tx)
    .await?;
    if duplicate {
        return Err(StoreError::RequestRejected(
            "private_name is already in use in this VPC".into(),
        ));
    }
    Ok(())
}

async fn prepare_vpc_spec(
    tx: &mut Transaction<'_, Postgres>,
    org: OrganizationId,
    project: ProjectId,
    id: ServiceInstanceId,
    spec: Value,
    creating: bool,
) -> Result<Value, StoreError> {
    let vpc: VpcSpec =
        serde_json::from_value(spec).map_err(|e| StoreError::RequestRejected(e.to_string()))?;
    vpc.validate()
        .map_err(|e| StoreError::RequestRejected(e.to_string()))?;
    if creating {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM service_instances WHERE organization_id = $1 AND provider = 'vpc'")
            .bind(org.0).fetch_one(&mut **tx).await?;
        if count >= 16 {
            return Err(StoreError::RequestRejected(
                "at most 16 VPCs are supported per organization".into(),
            ));
        }
    }
    let members: Vec<(Uuid, Value)> = sqlx::query_as(
        "SELECT id, spec FROM service_instances WHERE organization_id = $1 AND provider = 'flash'
         AND spec #>> '{network,vpc_id}' = $2",
    )
    .bind(org.0)
    .bind(id.to_string())
    .fetch_all(&mut **tx)
    .await?;
    for (_, spec) in &members {
        let flash: FlashSpec = serde_json::from_value(spec.clone())
            .map_err(|_| StoreError::Invariant("invalid Flash specification"))?;
        if flash.region != vpc.region
            || flash.network.as_ref().is_some_and(|n| {
                n.security_groups
                    .iter()
                    .any(|g| !vpc.security_groups.contains(g))
            })
        {
            return Err(StoreError::RequestRejected(
                "cannot remove an attached security group or change the region of an attached VPC"
                    .into(),
            ));
        }
    }
    // A service selector never grants access to a service outside this VPC.
    for rule in &vpc.rules {
        for peer in [&rule.source, &rule.destination] {
            if let VpcPeer::Service { service_id } = peer {
                let valid: bool = sqlx::query_scalar(
                    "SELECT EXISTS (SELECT 1 FROM service_instances WHERE id = $1 AND organization_id = $2
                     AND project_id = $3 AND provider = 'flash' AND state <> 'deleting'
                     AND spec #>> '{network,vpc_id}' = $4)"
                ).bind(service_id).bind(org.0).bind(project.0).bind(id.to_string()).fetch_one(&mut **tx).await?;
                if !valid {
                    return Err(StoreError::RequestRejected(
                        "rule service must be attached to this VPC".into(),
                    ));
                }
            }
        }
    }
    serde_json::to_value(vpc)
        .map_err(|_| StoreError::Invariant("could not serialize VPC specification"))
}

fn validate_flash_disk_update(
    existing: &Value,
    status: &Value,
    requested: &Value,
) -> Result<(), StoreError> {
    const GIB: u64 = 1024 * 1024 * 1024;
    let reported = status.get("status").unwrap_or(status);
    let retained = reported
        .get("persistent_storage_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .max(
            existing
                .get("persistent_storage_gib")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                * GIB,
        );
    let persistent = requested
        .get("persistent_storage_gib")
        .and_then(Value::as_u64)
        .map(|gib| gib * GIB);
    if persistent.is_some_and(|bytes| bytes < retained) {
        return Err(StoreError::RequestRejected(
            "persistent disks cannot be shrunk; choose a size at least as large as the existing disk".into(),
        ));
    }
    if existing.get("image") == requested.get("image")
        && let (Some(image), Some(rootfs), Some(total)) = (
            reported.get("image_size_bytes").and_then(Value::as_u64),
            requested.get("rootfs_storage_gib").and_then(Value::as_u64),
            requested
                .get("ephemeral_storage_gib")
                .and_then(Value::as_u64),
        )
        && image + rootfs * GIB + persistent.unwrap_or(retained) > total * GIB
    {
        return Err(StoreError::RequestRejected(
            "increase ephemeral_storage_gib to fit the image, requested container filesystem and existing persistent disk".into(),
        ));
    }
    Ok(())
}

async fn prepare_flash_spec(
    transaction: &mut Transaction<'_, Postgres>,
    organization_id: OrganizationId,
    principal_id: PrincipalId,
    excluded_service_id: Option<ServiceInstanceId>,
    existing_spec: Option<&Value>,
    spec: Value,
    quota: &ResourceQuotaLimits,
) -> Result<Value, StoreError> {
    let mut requested: FlashSpec = serde_json::from_value(spec)?;
    requested
        .validate_request()
        .map_err(|error| StoreError::RequestRejected(error.to_string()))?;
    validate_flash_gpu_access(transaction, organization_id, principal_id, &requested).await?;
    if requested.reserved_replicas() > quota.flash.max_replicas_per_service {
        return Err(StoreError::RequestRejected(format!(
            "Flash replica limit exceeded: {} requested, limit is {} per service",
            requested.reserved_replicas(),
            quota.flash.max_replicas_per_service
        )));
    }
    if requested.cpu_millis > quota.flash.max_cpu_millis_per_vm
        || requested.memory_mib > quota.flash.max_memory_mib_per_vm
        || requested.ephemeral_storage_gib > quota.flash.max_disk_gib_per_vm
    {
        return Err(StoreError::RequestRejected(format!(
            "Flash VM resources exceed the tenant ceiling of {} millicores, {} MiB memory, and {} GiB disk",
            quota.flash.max_cpu_millis_per_vm,
            quota.flash.max_memory_mib_per_vm,
            quota.flash.max_disk_gib_per_vm
        )));
    }

    let rows = sqlx::query_as::<_, FlashAllocationRow>(
        "SELECT id, organization_id, spec
         FROM service_instances
         WHERE provider = 'flash' AND state <> 'deleting'",
    )
    .fetch_all(&mut **transaction)
    .await?;
    let mut occupied_ports = BTreeSet::new();
    let mut organization_cpu_millis = 0_u64;
    let mut organization_memory_mib = 0_u64;
    let mut organization_ephemeral_storage_gib = 0_u64;
    let mut organization_replicas = 0_u64;
    let mut organization_services = 1_u64;
    for row in &rows {
        if excluded_service_id.is_some_and(|id| id.0 == row.id) {
            continue;
        }
        let stored: FlashSpec = serde_json::from_value(row.spec.clone())?;
        if stored.exposure.exposure_type == FlashExposureType::Public || stored.network.is_none() {
            occupied_ports.extend(
                stored
                    .ports
                    .iter()
                    .map(|port| (port.protocol, port.service_port)),
            );
        }
        if row.organization_id == organization_id.0 {
            organization_services += 1;
            organization_replicas += u64::from(stored.reserved_replicas());
            organization_cpu_millis +=
                u64::from(stored.reserved_replicas()) * u64::from(stored.cpu_millis);
            organization_memory_mib +=
                u64::from(stored.reserved_replicas()) * u64::from(stored.memory_mib);
            organization_ephemeral_storage_gib +=
                u64::from(stored.reserved_replicas()) * u64::from(stored.ephemeral_storage_gib);
        }
    }

    let existing_ports = existing_spec
        .map(|value| serde_json::from_value::<FlashSpec>(value.clone()))
        .transpose()?
        .map(|stored| {
            stored
                .ports
                .into_iter()
                .map(|port| ((port.protocol, port.name), port.service_port))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    for port in &mut requested.ports {
        if requested.network.is_some()
            && requested.exposure.exposure_type == FlashExposureType::Internal
        {
            port.service_port = port.container_port;
            continue;
        }
        let preserved = existing_ports
            .get(&(port.protocol, port.name.clone()))
            .copied()
            .filter(|value| (MIN_FLASH_SERVICE_PORT..=MAX_FLASH_SERVICE_PORT).contains(value))
            .filter(|value| !occupied_ports.contains(&(port.protocol, *value)));
        let assigned = preserved.or_else(|| {
            (MIN_FLASH_SERVICE_PORT..=MAX_FLASH_SERVICE_PORT)
                .find(|value| !occupied_ports.contains(&(port.protocol, *value)))
        });
        let Some(assigned) = assigned else {
            return Err(StoreError::RequestRejected(format!(
                "no free {} service ports remain in {MIN_FLASH_SERVICE_PORT}..={MAX_FLASH_SERVICE_PORT}",
                flash_protocol_name(port.protocol)
            )));
        };
        port.service_port = assigned;
        occupied_ports.insert((port.protocol, assigned));
    }

    organization_cpu_millis +=
        u64::from(requested.reserved_replicas()) * u64::from(requested.cpu_millis);
    organization_memory_mib +=
        u64::from(requested.reserved_replicas()) * u64::from(requested.memory_mib);
    organization_replicas += u64::from(requested.reserved_replicas());
    organization_ephemeral_storage_gib +=
        u64::from(requested.reserved_replicas()) * u64::from(requested.ephemeral_storage_gib);
    if organization_services > u64::from(quota.flash.max_services) {
        return Err(StoreError::RequestRejected(format!(
            "Flash service limit exceeded: {organization_services} requested, limit is {}",
            quota.flash.max_services
        )));
    }
    if organization_replicas > quota.flash.max_total_replicas {
        return Err(StoreError::RequestRejected(format!(
            "Flash tenant replica limit exceeded: {organization_replicas} requested, limit is {}",
            quota.flash.max_total_replicas
        )));
    }
    if organization_cpu_millis > quota.flash.max_total_cpu_millis {
        return Err(StoreError::RequestRejected(format!(
            "Flash tenant CPU limit exceeded: {organization_cpu_millis} millicores requested, limit is {}",
            quota.flash.max_total_cpu_millis
        )));
    }
    if organization_memory_mib > quota.flash.max_total_memory_mib {
        return Err(StoreError::RequestRejected(format!(
            "Flash tenant memory limit exceeded: {organization_memory_mib} MiB requested, limit is {} MiB",
            quota.flash.max_total_memory_mib
        )));
    }
    if organization_ephemeral_storage_gib > quota.flash.max_total_disk_gib {
        return Err(StoreError::RequestRejected(format!(
            "Flash tenant disk limit exceeded: {organization_ephemeral_storage_gib} GiB requested, limit is {} GiB",
            quota.flash.max_total_disk_gib
        )));
    }
    requested
        .validate()
        .map_err(|error| StoreError::RequestRejected(error.to_string()))?;
    Ok(serde_json::to_value(requested)?)
}

const fn flash_protocol_name(protocol: FlashProtocol) -> &'static str {
    match protocol {
        FlashProtocol::Tcp => "TCP",
        FlashProtocol::Udp => "UDP",
    }
}

async fn lock_flow_access_context_retention(
    transaction: &mut Transaction<'_, Postgres>,
    service_instance_id: ServiceInstanceId,
) -> Result<(), StoreError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::uuid::text, 0))")
        .bind(service_instance_id.0)
        .execute(&mut **transaction)
        .await?;
    Ok(())
}

async fn prune_flow_access_context_history(
    transaction: &mut Transaction<'_, Postgres>,
    service_instance_id: ServiceInstanceId,
) -> Result<(), StoreError> {
    sqlx::query(
        "DELETE FROM flow_access_contexts
         WHERE service_instance_id = $1
           AND context_id IN (
               SELECT context_id
               FROM flow_access_contexts
               WHERE service_instance_id = $1
               ORDER BY issued_at DESC, context_id DESC
               OFFSET $2
           )
           AND (revoked_at IS NOT NULL OR expires_at <= now())",
    )
    .bind(service_instance_id.0)
    .bind(MAX_FLOW_ACCESS_CONTEXT_RECORDS_PER_SERVICE)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

async fn cascade_flow_developer_credential_contexts(
    transaction: &mut Transaction<'_, Postgres>,
    scope: &FlowDeveloperCredentialMutationScopeRow,
    principal_id: PrincipalId,
) -> Result<u64, StoreError> {
    let contexts = sqlx::query_as::<_, FlowCredentialActiveContextRow>(
        "SELECT context_id, expires_at
         FROM flow_access_contexts
         WHERE credential_id = $1 AND organization_id = $2
           AND service_instance_id = $3 AND revoked_at IS NULL
           AND expires_at > now()
         ORDER BY context_id
         FOR UPDATE",
    )
    .bind(scope.credential_id)
    .bind(scope.organization_id)
    .bind(scope.service_instance_id)
    .fetch_all(&mut **transaction)
    .await?;
    if contexts.is_empty() {
        return Ok(0);
    }
    let context_ids = contexts
        .iter()
        .map(|context| context.context_id)
        .collect::<Vec<_>>();
    let context_count = u64::try_from(contexts.len())
        .map_err(|_| StoreError::Invariant("developer credential cascade count overflow"))?;
    let updated = sqlx::query(
        "UPDATE flow_access_contexts
         SET revoked_at = now()
         WHERE context_id = ANY($1) AND revoked_at IS NULL",
    )
    .bind(&context_ids)
    .execute(&mut **transaction)
    .await?;
    if updated.rows_affected() != context_count {
        return Err(StoreError::Invariant(
            "developer credential context cascade lost a locked row",
        ));
    }
    for context in &contexts {
        sqlx::query(
            "INSERT INTO outbox_events (id, topic, aggregate_id, payload)
             VALUES ($1, 'principal-context.revoke', $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(context.context_id)
        .bind(serde_json::json!({
            "context_id": context.context_id,
            "service_instance_id": ServiceInstanceId(scope.service_instance_id),
            "organization_id": OrganizationId(scope.organization_id),
            "project_id": ProjectId(scope.project_id),
            "principal_id": principal_id,
            "provider": "flow",
            "generation": scope.generation,
            "expires_at": context.expires_at.timestamp(),
        }))
        .execute(&mut **transaction)
        .await?;
    }
    Ok(context_count)
}

async fn lookup_user_by_email(
    transaction: &mut Transaction<'_, Postgres>,
    email: &str,
) -> Result<Option<User>, StoreError> {
    sqlx::query_as::<_, UserRow>(
        "SELECT id, email, display_name, password_hash, status, created_at
         FROM users WHERE lower(email) = lower($1)",
    )
    .bind(email)
    .fetch_optional(&mut **transaction)
    .await?
    .map(user_from_row)
    .transpose()
}

pub struct BootstrapAdmin<'a> {
    pub email: &'a str,
    pub display_name: &'a str,
    pub password_hash: &'a str,
    pub organization_slug: &'a str,
    pub organization_name: &'a str,
}

pub struct RegisterWithInvitation<'a> {
    pub code_hash: &'a [u8; 32],
    pub email: &'a str,
    pub display_name: &'a str,
    pub password_hash: &'a str,
}

pub struct OidcUser<'a> {
    pub issuer: &'a str,
    pub subject: &'a str,
    pub email: &'a str,
    pub display_name: &'a str,
}

#[derive(Clone, Debug)]
pub struct PasswordUser {
    pub user: User,
    pub password_hash: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Membership {
    pub organization_id: OrganizationId,
    pub organization_slug: String,
    pub organization_name: String,
    pub principal_id: PrincipalId,
    pub role: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct SessionUser {
    pub user: User,
    pub memberships: Vec<Membership>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CliDeviceAuthorization {
    pub id: Uuid,
    pub organization_id: OrganizationId,
    pub organization_slug: String,
    pub organization_name: String,
    pub status: String,
    pub expires_at: DateTime<Utc>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CliDeviceApprovalOutcome {
    Approved,
    NotFound,
    Expired,
    InvalidState,
    Forbidden,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliDeviceExchangeOutcome {
    Pending,
    SlowDown,
    Expired,
    Denied,
    InvalidDeviceCode,
    Issued {
        token_id: Uuid,
        user_id: UserId,
        organization_id: OrganizationId,
        expires_at: DateTime<Utc>,
    },
}

#[derive(Clone, Debug)]
pub struct CliAccessTokenPrincipal {
    pub token_id: Uuid,
    pub user: SessionUser,
    pub organization_id: OrganizationId,
    pub expires_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct CliDeviceAuthorizationRow {
    id: Uuid,
    organization_id: Uuid,
    organization_slug: String,
    organization_name: String,
    status: String,
    expires_at: DateTime<Utc>,
}

impl TryFrom<CliDeviceAuthorizationRow> for CliDeviceAuthorization {
    type Error = StoreError;

    fn try_from(row: CliDeviceAuthorizationRow) -> Result<Self, Self::Error> {
        if !matches!(
            row.status.as_str(),
            "pending" | "approved" | "denied" | "consumed"
        ) {
            return Err(StoreError::Invariant(
                "unknown CLI device authorization state",
            ));
        }
        Ok(Self {
            id: row.id,
            organization_id: OrganizationId(row.organization_id),
            organization_slug: row.organization_slug,
            organization_name: row.organization_name,
            status: row.status,
            expires_at: row.expires_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct CliDeviceExchangeRow {
    id: Uuid,
    organization_id: Uuid,
    approved_user_id: Option<Uuid>,
    status: String,
    interval_seconds: i32,
    expires_at: DateTime<Utc>,
    last_polled_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct CliAccessTokenRow {
    id: Uuid,
    user_id: Uuid,
    organization_id: Uuid,
    expires_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UserExternalIdentityRecord {
    pub issuer: String,
    pub subject: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize, sqlx::FromRow)]
pub struct UserLoginEventRecord {
    pub id: i64,
    pub user_id: Uuid,
    pub source_ip: Option<String>,
    pub authentication_method: String,
    pub occurred_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Serialize)]
pub struct OwnerAccountRecord {
    pub user: User,
    pub has_local_password: bool,
    pub external_identities: Vec<UserExternalIdentityRecord>,
    pub memberships: Vec<Membership>,
    pub last_login: Option<UserLoginEventRecord>,
    pub login_count: u64,
}

#[derive(sqlx::FromRow)]
struct FlashQuotaReconcileRow {
    id: Uuid,
    organization_id: Uuid,
    project_id: Uuid,
    generation: i64,
    principal_id: Uuid,
}

#[derive(sqlx::FromRow)]
struct FlashGpuReconcileRow {
    id: Uuid,
    organization_id: Uuid,
    project_id: Uuid,
    generation: i64,
    principal_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct GpuDeviceRow {
    id: Uuid,
    management_id: String,
    gpu_type: String,
    display_name: String,
    visibility: String,
    available: bool,
    assigned_user_ids: Vec<Uuid>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct GpuCatalogSnapshotRow {
    management_id: String,
    gpu_type: String,
    display_name: String,
    visibility: String,
    assigned_user_ids: Vec<Uuid>,
}

impl TryFrom<GpuDeviceRow> for GpuDeviceRecord {
    type Error = StoreError;

    fn try_from(row: GpuDeviceRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: row.id,
            management_id: row.management_id,
            gpu_type: row.gpu_type,
            display_name: row.display_name,
            visibility: GpuVisibility::try_from(row.visibility.as_str())?,
            available: row.available,
            assigned_user_ids: row.assigned_user_ids,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct GpuTypeAvailabilityRow {
    gpu_type: String,
    display_name: String,
    access: String,
    total: i64,
    available: i64,
}

impl TryFrom<GpuTypeAvailabilityRow> for GpuTypeAvailability {
    type Error = StoreError;

    fn try_from(row: GpuTypeAvailabilityRow) -> Result<Self, Self::Error> {
        Ok(Self {
            gpu_type: row.gpu_type,
            display_name: row.display_name,
            access: GpuVisibility::try_from(row.access.as_str())?,
            total: u32::try_from(row.total)
                .map_err(|_| StoreError::Invariant("GPU device count exceeds u32"))?,
            available: u32::try_from(row.available)
                .map_err(|_| StoreError::Invariant("GPU availability exceeds u32"))?,
        })
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ResourceQuotaUsage {
    pub flow_services: u64,
    pub flow_max_rooms_per_service: u64,
    pub flow_configured_rooms: u64,
    pub flow_max_participants_per_service: u64,
    pub flow_max_rate_limit_requests_per_second: u64,
    pub flow_max_rate_limit_burst: u64,
    pub flow_developer_credentials: u64,
    pub flow_max_developer_credentials_per_service: u64,
    pub flash_services: u64,
    pub flash_max_replicas_per_service: u64,
    pub flash_max_cpu_millis_per_vm: u64,
    pub flash_max_memory_mib_per_vm: u64,
    pub flash_max_disk_gib_per_vm: u64,
    pub flash_replicas: u64,
    pub flash_cpu_millis: u64,
    pub flash_memory_mib: u64,
    pub flash_disk_gib: u64,
    pub registry_storage_bytes: Option<u64>,
    pub registry_credentials: u64,
    pub syouyu_buckets: u64,
    pub syouyu_max_bytes_per_bucket: u64,
    pub syouyu_max_objects_per_bucket: u64,
    pub syouyu_configured_bytes: u64,
    pub syouyu_storage_bytes: Option<u64>,
    pub syouyu_credentials: u64,
}

impl ResourceQuotaUsage {
    fn add_flow_spec(&mut self, spec: &FlowSpec) {
        self.flow_services = self.flow_services.saturating_add(1);
        self.flow_max_rooms_per_service = self
            .flow_max_rooms_per_service
            .max(u64::from(spec.max_rooms));
        self.flow_configured_rooms = self
            .flow_configured_rooms
            .saturating_add(u64::from(spec.max_rooms));
        self.flow_max_participants_per_service = self
            .flow_max_participants_per_service
            .max(u64::from(spec.max_participants));
        self.flow_max_rate_limit_requests_per_second = self
            .flow_max_rate_limit_requests_per_second
            .max(u64::from(spec.rate_limit.requests_per_second));
        self.flow_max_rate_limit_burst = self
            .flow_max_rate_limit_burst
            .max(u64::from(spec.rate_limit.burst));
    }

    fn add_flash_spec(&mut self, spec: &FlashSpec) {
        let replicas = u64::from(spec.reserved_replicas());
        self.flash_services = self.flash_services.saturating_add(1);
        self.flash_max_replicas_per_service = self.flash_max_replicas_per_service.max(replicas);
        self.flash_max_cpu_millis_per_vm = self
            .flash_max_cpu_millis_per_vm
            .max(u64::from(spec.cpu_millis));
        self.flash_max_memory_mib_per_vm = self
            .flash_max_memory_mib_per_vm
            .max(u64::from(spec.memory_mib));
        self.flash_max_disk_gib_per_vm = self
            .flash_max_disk_gib_per_vm
            .max(u64::from(spec.ephemeral_storage_gib));
        self.flash_replicas = self.flash_replicas.saturating_add(replicas);
        self.flash_cpu_millis = self
            .flash_cpu_millis
            .saturating_add(replicas.saturating_mul(u64::from(spec.cpu_millis)));
        self.flash_memory_mib = self
            .flash_memory_mib
            .saturating_add(replicas.saturating_mul(u64::from(spec.memory_mib)));
        self.flash_disk_gib = self
            .flash_disk_gib
            .saturating_add(replicas.saturating_mul(u64::from(spec.ephemeral_storage_gib)));
    }

    fn add_syouyu_spec(&mut self, spec: &SyouyuSpec) {
        self.syouyu_buckets = self.syouyu_buckets.saturating_add(1);
        self.syouyu_max_bytes_per_bucket = self.syouyu_max_bytes_per_bucket.max(spec.quota_bytes);
        self.syouyu_max_objects_per_bucket =
            self.syouyu_max_objects_per_bucket.max(spec.quota_objects);
        self.syouyu_configured_bytes = self
            .syouyu_configured_bytes
            .saturating_add(spec.quota_bytes);
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ResourceQuotaTenant {
    pub organization: Organization,
    pub cloud_organization_id: Uuid,
    pub cloud_organization_name: String,
    pub management_account_id: Uuid,
    pub override_limits: Option<ResourceQuotaLimits>,
    pub effective_limits: ResourceQuotaLimits,
    pub usage: ResourceQuotaUsage,
}

#[derive(Clone, Debug, Deserialize, Serialize, sqlx::FromRow)]
pub struct RegistryCredentialRecord {
    pub id: Uuid,
    pub name: String,
    pub username: Option<String>,
    #[serde(skip_serializing)]
    pub harbor_robot_id: Option<i64>,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub struct AuthorizationContext {
    pub principal_id: PrincipalId,
    pub role: String,
    pub policies: Vec<PolicyDocument>,
    pub permissions_boundary: Option<PolicyDocument>,
}

#[derive(Clone, Debug)]
pub struct RealtimeMetricCollectionTarget {
    pub service_instance_id: ServiceInstanceId,
    pub organization_id: OrganizationId,
    pub project_id: ProjectId,
}

#[derive(Clone, Debug)]
pub struct NewRealtimeMetricSample {
    pub measured_at: DateTime<Utc>,
    pub active_rooms: i64,
    pub concurrent_connections: i64,
    pub sfu_participants: i64,
    pub p2p_connections: i64,
    pub ingress_bytes: i64,
    pub egress_bytes: i64,
    pub transferred_bytes: i64,
    pub turn_allocations: Option<i64>,
    pub room_limit: Option<i64>,
}

pub struct NewFlowDeveloperCredential<'a> {
    pub organization_id: OrganizationId,
    pub service_instance_id: ServiceInstanceId,
    pub created_by: PrincipalId,
    pub name: &'a str,
    pub prefix: &'a str,
    pub secret_hash: &'a [u8; 32],
    pub permissions: &'a [String],
    pub expires_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, sqlx::FromRow)]
pub struct FlowDeveloperCredentialRecord {
    pub id: Uuid,
    pub name: String,
    pub prefix: String,
    pub permissions: Vec<String>,
    pub expires_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct FlowDeveloperCredentialIssuer {
    pub credential_id: Uuid,
    pub organization_id: Uuid,
    pub service_instance_id: Uuid,
    pub principal_id: Uuid,
    pub user_id: Option<Uuid>,
    pub is_iam_role: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FlowDeveloperCredentialRevocation {
    pub credential_revoked: bool,
    pub contexts_revoked: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FlowDeveloperCredentialRotation {
    pub credential: FlowDeveloperCredentialRecord,
    pub contexts_revoked: u64,
}

pub struct NewFlowAccessContext<'a> {
    pub context_id: Uuid,
    pub organization_id: OrganizationId,
    pub project_id: ProjectId,
    pub service_instance_id: ServiceInstanceId,
    pub credential_id: Option<Uuid>,
    pub principal_id: PrincipalId,
    pub permissions: &'a [String],
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

pub struct DeveloperCredentialMint<'a> {
    pub prefix: &'a str,
    pub secret_hash: &'a [u8; 32],
    pub context_id: Uuid,
    pub principal_id: PrincipalId,
    pub permissions: &'a [String],
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub enum DeveloperCredentialMintOutcome {
    Issued(DeveloperCredentialMintScope),
    InvalidCredential,
    PermissionDenied,
    ServiceInstanceNotReady,
}

#[derive(Clone, Debug)]
pub struct DeveloperCredentialMintScope {
    pub credential_id: Uuid,
    pub organization_id: OrganizationId,
    pub project_id: ProjectId,
    pub service_instance_id: ServiceInstanceId,
    pub service_spec: Value,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, sqlx::FromRow)]
pub struct FlowAccessContextRecord {
    pub context_id: Uuid,
    pub credential_id: Option<Uuid>,
    pub principal_id: Uuid,
    pub permissions: Vec<String>,
    pub issued_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub revoked_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize, sqlx::FromRow)]
pub struct RealtimeMetricHistorySample {
    pub sampled_at: DateTime<Utc>,
    pub measured_at: DateTime<Utc>,
    pub active_rooms: i64,
    pub concurrent_connections: i64,
    pub sfu_participants: i64,
    pub p2p_connections: i64,
    pub ingress_bytes: i64,
    pub egress_bytes: i64,
    pub transferred_bytes: i64,
    pub turn_allocations: Option<i64>,
    pub room_limit: Option<i64>,
}

pub struct AuditEvent<'a> {
    pub organization_id: Option<OrganizationId>,
    pub principal_id: Option<PrincipalId>,
    pub user_id: Option<UserId>,
    pub request_id: &'a str,
    pub source_ip: Option<&'a str>,
    pub action: &'a str,
    pub resource: &'a str,
    pub decision: &'a str,
    pub reason: &'a str,
    pub metadata: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize, sqlx::FromRow)]
pub struct OutboxEvent {
    pub id: Uuid,
    pub topic: String,
    pub aggregate_id: Uuid,
    pub payload: Value,
    pub attempts: i32,
}

#[derive(Clone, Debug, Deserialize, Serialize, sqlx::FromRow)]
pub struct ApiKeyRecord {
    pub id: Uuid,
    pub organization_id: Uuid,
    pub principal_id: Uuid,
    pub name: String,
    pub prefix: String,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_used_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, sqlx::FromRow)]
pub struct ApiKeyPrincipal {
    pub api_key_id: Uuid,
    pub organization_id: Uuid,
    pub principal_id: Uuid,
}

#[derive(Default)]
pub struct AuditEventFilter {
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    pub action: Option<String>,
    pub decision: Option<String>,
    pub principal_id: Option<Uuid>,
    pub resource: Option<String>,
    pub before: Option<(DateTime<Utc>, i64)>,
}

#[derive(Clone, Debug, Deserialize, Serialize, sqlx::FromRow)]
pub struct AuditEventRecord {
    pub id: i64,
    pub occurred_at: DateTime<Utc>,
    pub organization_id: Option<Uuid>,
    pub principal_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub request_id: String,
    pub source_ip: Option<String>,
    pub action: String,
    pub resource: String,
    pub decision: String,
    pub reason: String,
    pub metadata: Value,
}

#[derive(sqlx::FromRow)]
struct UserRow {
    id: Uuid,
    email: String,
    display_name: String,
    password_hash: Option<String>,
    status: String,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct OwnerAccountRow {
    id: Uuid,
    email: String,
    display_name: String,
    status: String,
    created_at: DateTime<Utc>,
    has_local_password: bool,
    external_identities: Value,
    memberships: Value,
    last_login_id: Option<i64>,
    last_login_ip: Option<String>,
    last_login_authentication_method: Option<String>,
    last_login_occurred_at: Option<DateTime<Utc>>,
    login_count: i64,
}

impl TryFrom<UserRow> for PasswordUser {
    type Error = StoreError;

    fn try_from(row: UserRow) -> Result<Self, Self::Error> {
        let password_hash = row
            .password_hash
            .clone()
            .ok_or(StoreError::Invariant("password user has no password hash"))?;
        Ok(Self {
            user: user_from_row(row)?,
            password_hash,
        })
    }
}

fn user_from_row(row: UserRow) -> Result<User, StoreError> {
    let status = match row.status.as_str() {
        "active" => UserStatus::Active,
        "suspended" => UserStatus::Suspended,
        _ => return Err(StoreError::Invariant("unknown user status")),
    };
    Ok(User {
        id: UserId(row.id),
        email: row.email,
        display_name: row.display_name,
        status,
        created_at: row.created_at,
    })
}

fn owner_account_from_row(row: OwnerAccountRow) -> Result<OwnerAccountRecord, StoreError> {
    let external_identities = serde_json::from_value(row.external_identities)?;
    let memberships = serde_json::from_value(row.memberships)?;
    let last_login = match (
        row.last_login_id,
        row.last_login_authentication_method,
        row.last_login_occurred_at,
    ) {
        (Some(id), Some(authentication_method), Some(occurred_at)) => Some(UserLoginEventRecord {
            id,
            user_id: row.id,
            source_ip: row.last_login_ip,
            authentication_method,
            occurred_at,
        }),
        (None, None, None) => None,
        _ => return Err(StoreError::Invariant("incomplete latest login event")),
    };
    let login_count = u64::try_from(row.login_count)
        .map_err(|_| StoreError::Invariant("negative login event count"))?;
    Ok(OwnerAccountRecord {
        user: user_from_row(UserRow {
            id: row.id,
            email: row.email,
            display_name: row.display_name,
            password_hash: None,
            status: row.status,
            created_at: row.created_at,
        })?,
        has_local_password: row.has_local_password,
        external_identities,
        memberships,
        last_login,
        login_count,
    })
}

#[derive(sqlx::FromRow)]
struct MembershipRow {
    organization_id: Uuid,
    principal_id: Uuid,
    role: String,
    organization_slug: String,
    organization_name: String,
}

impl TryFrom<MembershipRow> for Membership {
    type Error = StoreError;

    fn try_from(row: MembershipRow) -> Result<Self, Self::Error> {
        if !matches!(row.role.as_str(), "owner" | "admin" | "member") {
            return Err(StoreError::Invariant("unknown membership role"));
        }
        Ok(Self {
            organization_id: OrganizationId(row.organization_id),
            organization_slug: row.organization_slug,
            organization_name: row.organization_name,
            principal_id: PrincipalId(row.principal_id),
            role: row.role,
        })
    }
}

#[derive(sqlx::FromRow)]
struct MembershipAuthRow {
    principal_id: Uuid,
    role: String,
}

#[derive(sqlx::FromRow)]
struct OrganizationRow {
    id: Uuid,
    slug: String,
    name: String,
    created_at: DateTime<Utc>,
}

impl TryFrom<OrganizationRow> for Organization {
    type Error = StoreError;

    fn try_from(row: OrganizationRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: OrganizationId(row.id),
            slug: row.slug,
            name: row.name,
            created_at: row.created_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ProjectRow {
    id: Uuid,
    organization_id: Uuid,
    slug: String,
    name: String,
    created_at: DateTime<Utc>,
}

impl TryFrom<ProjectRow> for Project {
    type Error = StoreError;

    fn try_from(row: ProjectRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: ProjectId(row.id),
            organization_id: OrganizationId(row.organization_id),
            slug: row.slug,
            name: row.name,
            created_at: row.created_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PrincipalRow {
    id: Uuid,
    organization_id: Uuid,
    kind: String,
    name: String,
    user_id: Option<Uuid>,
    enabled: bool,
    created_at: DateTime<Utc>,
}

impl TryFrom<PrincipalRow> for Principal {
    type Error = StoreError;

    fn try_from(row: PrincipalRow) -> Result<Self, Self::Error> {
        let kind = match row.kind.as_str() {
            "user" => PrincipalKind::User,
            "service_account" => PrincipalKind::ServiceAccount,
            _ => return Err(StoreError::Invariant("unknown principal kind")),
        };
        Ok(Self {
            id: PrincipalId(row.id),
            organization_id: OrganizationId(row.organization_id),
            kind,
            name: row.name,
            user_id: row.user_id.map(UserId),
            enabled: row.enabled,
            created_at: row.created_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct PolicyRow {
    id: Uuid,
    organization_id: Uuid,
    name: String,
    document: Value,
    semantics_digest: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl TryFrom<PolicyRow> for IamPolicy {
    type Error = StoreError;

    fn try_from(row: PolicyRow) -> Result<Self, Self::Error> {
        Ok(Self {
            id: PolicyId(row.id),
            organization_id: OrganizationId(row.organization_id),
            name: row.name,
            document: serde_json::from_value(row.document)?,
            semantics_digest: row.semantics_digest,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(sqlx::FromRow)]
struct ServiceRow {
    id: Uuid,
    organization_id: Uuid,
    project_id: Uuid,
    provider: String,
    name: String,
    generation: i64,
    state: String,
    spec: Value,
    status: Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct FlashAllocationRow {
    id: Uuid,
    organization_id: Uuid,
    spec: Value,
}

#[derive(sqlx::FromRow)]
struct FlowAllocationRow {
    id: Uuid,
    spec: Value,
}

#[derive(sqlx::FromRow)]
struct SyouyuAllocationRow {
    id: Uuid,
    spec: Value,
}

#[derive(sqlx::FromRow)]
struct ResourceQuotaTenantRow {
    id: Uuid,
    slug: String,
    name: String,
    created_at: DateTime<Utc>,
    override_limits: Option<Value>,
    cloud_organization_id: Uuid,
    cloud_organization_name: String,
    management_account_id: Uuid,
}

#[derive(sqlx::FromRow)]
struct TenantServiceAllocationRow {
    organization_id: Uuid,
    provider: String,
    spec: Value,
}

#[derive(sqlx::FromRow)]
struct TenantCredentialUsageRow {
    organization_id: Uuid,
    active_credentials: i64,
}

#[derive(sqlx::FromRow)]
struct RealtimeMetricCollectionTargetRow {
    id: Uuid,
    organization_id: Uuid,
    project_id: Uuid,
}

#[derive(sqlx::FromRow)]
struct DeveloperCredentialMintRow {
    credential_id: Uuid,
    created_by: Uuid,
    organization_id: Uuid,
    project_id: Uuid,
    service_instance_id: Uuid,
    permissions: Vec<String>,
    service_state: String,
    service_spec: Value,
}

#[derive(sqlx::FromRow)]
struct FlowAccessContextRevocationRow {
    expires_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
    project_id: Uuid,
    generation: i64,
}

#[derive(sqlx::FromRow)]
struct DeveloperCredentialContextScopeRow {
    credential_id: Uuid,
    created_by: Uuid,
    organization_id: Uuid,
    project_id: Uuid,
    service_instance_id: Uuid,
    generation: i64,
}

#[derive(sqlx::FromRow)]
struct DeveloperCredentialContextRevocationRow {
    principal_id: Uuid,
    expires_at: DateTime<Utc>,
    revoked_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct FlowDeveloperCredentialMutationScopeRow {
    credential_id: Uuid,
    revoked_at: Option<DateTime<Utc>>,
    organization_id: Uuid,
    project_id: Uuid,
    service_instance_id: Uuid,
    generation: i64,
}

#[derive(sqlx::FromRow)]
struct FlowCredentialActiveContextRow {
    context_id: Uuid,
    expires_at: DateTime<Utc>,
}

impl From<RealtimeMetricCollectionTargetRow> for RealtimeMetricCollectionTarget {
    fn from(row: RealtimeMetricCollectionTargetRow) -> Self {
        Self {
            service_instance_id: ServiceInstanceId(row.id),
            organization_id: OrganizationId(row.organization_id),
            project_id: ProjectId(row.project_id),
        }
    }
}

impl TryFrom<ServiceRow> for ServiceInstance {
    type Error = StoreError;

    fn try_from(row: ServiceRow) -> Result<Self, Self::Error> {
        let state = match row.state.as_str() {
            "provisioning" => ServiceState::Provisioning,
            "ready" => ServiceState::Ready,
            "updating" => ServiceState::Updating,
            "deleting" => ServiceState::Deleting,
            "error" => ServiceState::Error,
            _ => return Err(StoreError::Invariant("unknown service state")),
        };
        Ok(Self {
            id: ServiceInstanceId(row.id),
            organization_id: OrganizationId(row.organization_id),
            project_id: ProjectId(row.project_id),
            provider: row.provider,
            name: row.name,
            generation: row.generation,
            state,
            spec: row.spec,
            status: row.status,
            created_at: row.created_at,
            updated_at: row.updated_at,
        })
    }
}

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("resource already exists")]
    AlreadyExists,
    #[error("resource state conflicts with the requested operation")]
    Conflict,
    #[error("database migration failed: {0}")]
    Migration(#[from] sqlx::migrate::MigrateError),
    #[error("resource was not found")]
    NotFound,
    #[error("request was rejected: {0}")]
    RequestRejected(String),
    #[error("database invariant violated: {0}")]
    Invariant(&'static str),
    #[error("invitation is invalid, expired, revoked, or exhausted")]
    InvitationUnavailable,
    #[error("database operation failed: {0}")]
    Sql(#[from] sqlx::Error),
    #[error("stored JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
}

#[cfg(test)]
mod tests {
    use super::ResourceQuotaUsage;
    use heterocloud_domain::{FlashSpec, FlowRateLimit, FlowSpec};
    use serde_json::json;

    #[test]
    fn resource_usage_tracks_totals_and_per_service_maxima()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut usage = ResourceQuotaUsage::default();
        usage.add_flow_spec(&FlowSpec {
            region: "heteronet-global".to_owned(),
            max_participants: 30,
            max_rooms: 10,
            rate_limit: FlowRateLimit {
                requests_per_second: 5,
                burst: 10,
            },
            metadata: json!({}),
        });
        usage.add_flow_spec(&FlowSpec {
            region: "heteronet-global".to_owned(),
            max_participants: 25,
            max_rooms: 20,
            rate_limit: FlowRateLimit {
                requests_per_second: 8,
                burst: 16,
            },
            metadata: json!({}),
        });
        for spec in [
            json!({
                "region": "heteronet-global",
                "image": "registry.example.test/game:v1",
                "replicas": 2,
                "cpu_millis": 500,
                "memory_mib": 512,
                "ephemeral_storage_gib": 3,
                "ports": [],
                "exposure": {"type": "public", "traffic_mode": "forwarded"},
                "env": {}, "command": [], "args": [], "metadata": {}
            }),
            json!({
                "region": "heteronet-global",
                "image": "registry.example.test/game:v2",
                "autoscaling": {"min_replicas": 1, "max_replicas": 6, "target_cpu_utilization_percent": 70},
                "replicas": 3,
                "cpu_millis": 1000,
                "memory_mib": 256,
                "ephemeral_storage_gib": 2,
                "ports": [],
                "exposure": {"type": "public", "traffic_mode": "forwarded"},
                "env": {}, "command": [], "args": [], "metadata": {}
            }),
        ] {
            usage.add_flash_spec(&serde_json::from_value::<FlashSpec>(spec)?);
        }

        assert_eq!(usage.flow_services, 2);
        assert_eq!(usage.flow_configured_rooms, 30);
        assert_eq!(usage.flow_max_rooms_per_service, 20);
        assert_eq!(usage.flow_max_participants_per_service, 30);
        assert_eq!(usage.flow_max_rate_limit_requests_per_second, 8);
        assert_eq!(usage.flow_max_rate_limit_burst, 16);
        assert_eq!(usage.flash_services, 2);
        assert_eq!(usage.flash_replicas, 8);
        assert_eq!(usage.flash_max_replicas_per_service, 6);
        assert_eq!(usage.flash_max_cpu_millis_per_vm, 1_000);
        assert_eq!(usage.flash_max_memory_mib_per_vm, 512);
        assert_eq!(usage.flash_max_disk_gib_per_vm, 3);
        assert_eq!(usage.flash_cpu_millis, 7_000);
        assert_eq!(usage.flash_memory_mib, 2_560);
        assert_eq!(usage.flash_disk_gib, 18);
        Ok(())
    }
}
