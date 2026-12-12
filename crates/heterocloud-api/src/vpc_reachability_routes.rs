use heterocloud_domain::{FlashProtocol, FlashSpec, VpcSpec, vpc::FlashVpcAttachment};
use serde::{Deserialize, Serialize};

use super::*;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConnectionQuery {
    source_service_id: Uuid,
    destination_service_id: Uuid,
    protocol: FlashProtocol,
    port: u16,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    MatchingRule,
    NotAttached,
    PortNotDeclared,
    NoMatchingRule,
}

pub(super) async fn check(
    State(state): State<Arc<AppState>>,
    Path((org, vpc_id)): Path<(Uuid, Uuid)>,
    Query(query): Query<ConnectionQuery>,
    headers: HeaderMap,
    jar: CookieJar,
) -> Result<Response, ApiError> {
    if query.port == 0 {
        return Err(ApiError::BadRequest(
            "port must be between 1 and 65535".into(),
        ));
    }
    let actor = authenticated_actor(&state, &headers, &jar).await?;
    authorize_actor(
        &state,
        &actor,
        OrganizationId(org),
        "vpc:GetNetwork",
        &vpc_resource(org, Some(vpc_id)),
    )
    .await?;
    let source_id = query.source_service_id;
    let destination_id = query.destination_service_id;
    for id in
        std::iter::once(source_id).chain((destination_id != source_id).then_some(destination_id))
    {
        authorize_actor(
            &state,
            &actor,
            OrganizationId(org),
            "flash:GetInstance",
            &flash_service_resource(org, id),
        )
        .await?;
    }

    // Read the network and both endpoint specs in a single database snapshot.
    let instances = state
        .store
        .service_instances_by_ids(OrganizationId(org), &[vpc_id, source_id, destination_id])
        .await
        .map_err(ApiError::from_store)?;
    let find = |id, provider: &str| {
        instances
            .iter()
            .find(|instance| instance.id.0 == id && instance.provider == provider)
            .ok_or(ApiError::NotFound)
    };
    let network = find(vpc_id, "vpc")?;
    let source = find(source_id, "flash")?;
    let destination = find(destination_id, "flash")?;
    if [network, source, destination]
        .iter()
        .any(|instance| instance.state == ServiceState::Deleting)
    {
        return Err(ApiError::ServiceInstanceNotReady);
    }
    let (reason, matched_rule_numbers) = evaluate(network, source, destination, &query)?;
    Ok(no_store_response(Json(json!({
        "allowed": reason == Reason::MatchingRule,
        "reason": reason,
        "matched_rule_numbers": matched_rule_numbers,
        "vpc_generation": network.generation,
        "source_generation": source.generation,
        "destination_generation": destination.generation,
    }))))
}

fn attachment<'a>(
    network: &ServiceInstance,
    spec: &VpcSpec,
    endpoint: &ServiceInstance,
    workload: &'a FlashSpec,
) -> Option<&'a FlashVpcAttachment> {
    workload.network.as_ref().filter(|attachment| {
        attachment.vpc_id == network.id.0
            && endpoint.project_id == network.project_id
            && workload.region == spec.region
            && attachment
                .security_groups
                .iter()
                .all(|group| spec.security_groups.contains(group))
    })
}

fn evaluate(
    network: &ServiceInstance,
    source: &ServiceInstance,
    destination: &ServiceInstance,
    query: &ConnectionQuery,
) -> Result<(Reason, Vec<usize>), ApiError> {
    let spec: VpcSpec = Deserialize::deserialize(&network.spec).map_err(|_| ApiError::Internal)?;
    let source_spec: FlashSpec =
        Deserialize::deserialize(&source.spec).map_err(|_| ApiError::Internal)?;
    let destination_spec: FlashSpec =
        Deserialize::deserialize(&destination.spec).map_err(|_| ApiError::Internal)?;
    let (Some(from), Some(to)) = (
        attachment(network, &spec, source, &source_spec),
        attachment(network, &spec, destination, &destination_spec),
    ) else {
        return Ok((Reason::NotAttached, Vec::new()));
    };
    if !destination_spec
        .ports
        .iter()
        .any(|port| port.protocol == query.protocol && port.container_port == query.port)
    {
        return Ok((Reason::PortNotDeclared, Vec::new()));
    }
    let matches = spec
        .rules
        .iter()
        .enumerate()
        .filter_map(|(index, rule)| {
            rule.allows_connection(
                source.id.0,
                &from.security_groups,
                destination.id.0,
                &to.security_groups,
                query.protocol,
                query.port,
            )
            .then_some(index + 1)
        })
        .collect::<Vec<_>>();
    let reason = if matches.is_empty() {
        Reason::NoMatchingRule
    } else {
        Reason::MatchingRule
    };
    Ok((reason, matches))
}
