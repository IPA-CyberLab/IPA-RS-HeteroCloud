use std::{env, error::Error};

use heterocloud_store::{AuditEventFilter, BootstrapAdmin, Store};
use uuid::Uuid;

#[tokio::test]
async fn filtered_audit_pages_are_tenant_scoped_and_break_timestamp_ties()
-> Result<(), Box<dyn Error>> {
    let Ok(url) = env::var("HETEROCLOUD_STORE_TEST_DATABASE_URL") else {
        return Ok(());
    };
    let store = Store::connect(&url, 4).await?;
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(store.pool())
        .await?;
    assert!(database.starts_with("heterocloud_test_"));
    store.migrate().await?;

    let slug = format!("audit-{}", Uuid::new_v4().simple());
    let owner = store
        .bootstrap_admin(BootstrapAdmin {
            email: &format!("{slug}@example.test"),
            display_name: "Audit test",
            password_hash: "test-only",
            organization_slug: &slug,
            organization_name: "Audit test",
        })
        .await?;
    let org = owner.memberships[0].organization_id;
    let other_org = store
        .create_organization(owner.user.id, &format!("{slug}-other"), "Other tenant")
        .await?
        .id;
    let start = "2026-01-01T00:00:00Z".parse()?;
    let tied = "2026-01-02T00:00:00Z".parse()?;
    let end = "2026-01-03T00:00:00Z".parse()?;
    let mut expected = Vec::new();
    let principal = owner.memberships[0].principal_id.0;
    let resource = "test:resource/example+one";
    for (tenant, time, actor, target, action, decision, matches) in [
        (
            org,
            start,
            Some(principal),
            resource,
            "test:Update",
            "deny",
            true,
        ),
        (
            org,
            tied,
            Some(principal),
            resource,
            "test:Update",
            "deny",
            true,
        ),
        (
            org,
            tied,
            Some(principal),
            resource,
            "test:Update",
            "deny",
            true,
        ),
        (
            org,
            end,
            Some(principal),
            resource,
            "test:Update",
            "deny",
            false,
        ),
        (
            org,
            tied,
            Some(principal),
            resource,
            "test:Delete",
            "deny",
            false,
        ),
        (
            org,
            tied,
            Some(principal),
            resource,
            "test:Update",
            "allow",
            false,
        ),
        (
            other_org,
            tied,
            Some(principal),
            resource,
            "test:Update",
            "deny",
            false,
        ),
        (org, tied, None, resource, "test:Update", "deny", false),
        (
            org,
            tied,
            Some(principal),
            "test:resource/example+one/other",
            "test:Update",
            "deny",
            false,
        ),
    ] {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO audit_events
                (organization_id, occurred_at, principal_id, request_id, action, resource, decision, reason)
             VALUES ($1, $2, $3, 'test-request', $4, $5, $6, 'test')
             RETURNING id",
        )
        .bind(tenant.0)
        .bind(time)
        .bind(actor)
        .bind(action)
        .bind(target)
        .bind(decision)
        .fetch_one(store.pool())
        .await?;
        if matches {
            expected.push(id);
        }
    }
    expected.reverse();

    let mut filter = AuditEventFilter {
        start_time: Some(start),
        end_time: Some(end),
        action: Some("test:Update".into()),
        decision: Some("deny".into()),
        principal_id: Some(principal),
        resource: Some(resource.into()),
        before: None,
    };
    let mut actual = Vec::new();
    for _ in 0..expected.len() {
        let page = store.list_audit_events(org, &filter, 1).await?;
        assert_eq!(page.len(), 1);
        actual.push(page[0].id);
        filter.before = Some((page[0].occurred_at, page[0].id));
    }
    assert_eq!(actual, expected);
    assert!(store.list_audit_events(org, &filter, 1).await?.is_empty());
    Ok(())
}
