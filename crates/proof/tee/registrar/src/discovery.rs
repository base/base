//! AWS ALB target group instance discovery.

use std::{collections::HashMap, future::Future};

use aws_sdk_ec2::{
    Client as Ec2Client,
    error::{ProvideErrorMetadata, SdkError},
    operation::describe_instances::DescribeInstancesError,
    types::Reservation,
};
use aws_sdk_elasticloadbalancingv2::Client as ElbClient;
use tracing::{debug, warn};
use url::Url;

use crate::{
    DiscoveryResult, InstanceDiscovery, InstanceHealthStatus, ProverInstance, RegistrarError,
    Result,
};

/// AWS EC2 error code returned when one or more requested instance IDs do not exist.
const INVALID_INSTANCE_ID_NOT_FOUND: &str = "InvalidInstanceID.NotFound";

/// Discovers prover instances via AWS Elastic Load Balancing target groups.
///
/// Queries `describe_target_health` to enumerate registered targets, then
/// resolves each EC2 instance's private IP address via `describe_instances`.
/// Health state is mapped from the ALB target health state.
#[derive(Debug)]
pub struct AwsTargetGroupDiscovery {
    elb_client: ElbClient,
    ec2_client: Ec2Client,
    target_group_arn: String,
    port: u16,
}

impl AwsTargetGroupDiscovery {
    /// Creates a new `AwsTargetGroupDiscovery` with the given AWS config.
    pub fn new(aws_config: &aws_config::SdkConfig, target_group_arn: String, port: u16) -> Self {
        let elb_client = ElbClient::new(aws_config);
        let ec2_client = Ec2Client::new(aws_config);
        Self { elb_client, ec2_client, target_group_arn, port }
    }

    /// Builds prover instances from EC2 reservations and removes matched IDs from `health_map`.
    pub fn assemble_prover_instances(
        reservations: &[Reservation],
        health_map: &mut HashMap<String, InstanceHealthStatus>,
        port: u16,
    ) -> Result<Vec<ProverInstance>> {
        let mut instances = Vec::with_capacity(health_map.len());
        for instance in reservations.iter().flat_map(|r| r.instances()) {
            let Some(instance_id) = instance.instance_id() else {
                continue;
            };
            let Some(private_ip) = instance.private_ip_address() else {
                warn!(instance_id = %instance_id, "EC2 instance present but missing private IP");
                continue;
            };
            let Some(health_status) = health_map.remove(instance_id) else {
                continue;
            };
            let endpoint = Url::parse(&format!("http://{private_ip}:{port}"))
                .map_err(|e| RegistrarError::Discovery(Box::new(e)))?;
            debug!(
                instance_id = %instance_id,
                endpoint = %endpoint,
                health = ?health_status,
                "discovered AWS prover instance"
            );
            instances.push(ProverInstance {
                instance_id: instance_id.to_string(),
                endpoint,
                health_status,
            });
        }
        Ok(instances)
    }

    /// Returns `true` when `err` is an EC2 `InvalidInstanceID.NotFound` service error.
    pub fn is_instance_not_found<R>(err: &SdkError<DescribeInstancesError, R>) -> bool {
        err.as_service_error().and_then(ProvideErrorMetadata::code)
            == Some(INVALID_INSTANCE_ID_NOT_FOUND)
    }

    /// Fetches EC2 reservations for `instance_ids`, paginating via `next_token` and bisecting
    /// batches that fail with `InvalidInstanceID.NotFound` so healthy targets still resolve.
    pub async fn fetch_reservations_with_fallback<F, Fut>(
        instance_ids: Vec<String>,
        mut fetch_page: F,
    ) -> Result<Vec<Reservation>>
    where
        F: FnMut(Vec<String>, Option<String>) -> Fut,
        Fut: Future<Output = Result<Option<(Vec<Reservation>, Option<String>)>>>,
    {
        let mut reservations = Vec::new();
        let mut pending_batches = vec![instance_ids];

        while let Some(batch) = pending_batches.pop() {
            if batch.is_empty() {
                continue;
            }

            let mut batch_reservations = Vec::new();
            let mut next_token: Option<String> = None;
            let mut batch_not_found = false;

            loop {
                let Some((page_reservations, new_token)) =
                    fetch_page(batch.clone(), next_token.clone()).await?
                else {
                    batch_not_found = true;
                    break;
                };
                batch_reservations.extend(page_reservations);
                match new_token {
                    Some(token)
                        if !token.is_empty() && next_token.as_deref() != Some(token.as_str()) =>
                    {
                        next_token = Some(token);
                    }
                    _ => break,
                }
            }

            if batch_not_found {
                if batch.len() == 1 {
                    warn!(
                        instance_id = %batch[0],
                        "EC2 describe_instances reported InvalidInstanceID.NotFound"
                    );
                } else {
                    let mid = batch.len() / 2;
                    let right = batch[mid..].to_vec();
                    let left = batch[..mid].to_vec();
                    // Push right first so left is processed next in deterministic order.
                    pending_batches.push(right);
                    pending_batches.push(left);
                }
            } else {
                reservations.extend(batch_reservations);
            }
        }

        Ok(reservations)
    }
}

impl InstanceDiscovery for AwsTargetGroupDiscovery {
    async fn discover_instances(&self) -> Result<DiscoveryResult> {
        let elb_resp = self
            .elb_client
            .describe_target_health()
            .target_group_arn(&self.target_group_arn)
            .send()
            .await
            .map_err(|e| RegistrarError::Discovery(Box::new(e)))?;

        let mut health_map: HashMap<String, InstanceHealthStatus> = HashMap::new();
        for desc in elb_resp.target_health_descriptions() {
            let Some(instance_id) = desc.target().and_then(|t| t.id()) else {
                warn!("target group entry missing instance ID, skipping");
                continue;
            };
            if !instance_id.starts_with("i-") {
                warn!(
                    id = %instance_id,
                    "target is not an instance-type target (id does not start with \
                     'i-'); is the target group type set to 'instance'? skipping"
                );
                continue;
            }
            let health_status = desc
                .target_health()
                .and_then(|h| h.state())
                .map(|s| match s.as_str() {
                    "initial" => InstanceHealthStatus::Initial,
                    "healthy" => InstanceHealthStatus::Healthy,
                    "draining" => InstanceHealthStatus::Draining,
                    _ => InstanceHealthStatus::Unhealthy,
                })
                .unwrap_or(InstanceHealthStatus::Unhealthy);

            health_map.entry(instance_id.to_string()).or_insert(health_status);
        }

        if health_map.is_empty() {
            return Ok(DiscoveryResult::default());
        }

        let mut instance_ids: Vec<String> = health_map.keys().cloned().collect();
        instance_ids.sort();

        let reservations =
            Self::fetch_reservations_with_fallback(instance_ids, |batch, next_token| async move {
                match self
                    .ec2_client
                    .describe_instances()
                    .set_instance_ids(Some(batch))
                    .set_next_token(next_token)
                    .send()
                    .await
                {
                    Ok(resp) => Ok(Some((resp.reservations.unwrap_or_default(), resp.next_token))),
                    Err(err) if Self::is_instance_not_found(&err) => Ok(None),
                    Err(err) => Err(RegistrarError::Discovery(Box::new(err))),
                }
            })
            .await?;

        let instances = Self::assemble_prover_instances(&reservations, &mut health_map, self.port)?;

        let mut unresolved_instance_ids: Vec<_> = health_map.into_keys().collect();
        unresolved_instance_ids.sort();
        for instance_id in &unresolved_instance_ids {
            warn!(
                instance_id = %instance_id,
                "EC2 response missing or incomplete data for ELB target"
            );
        }

        Ok(DiscoveryResult { instances, unresolved_instance_ids })
    }
}

#[cfg(test)]
mod tests {
    use aws_sdk_ec2::types::{Instance, Reservation};
    use url::Url;

    use super::*;

    fn reservation(instances: Vec<Instance>) -> Reservation {
        Reservation::builder().set_instances(Some(instances)).build()
    }

    fn instance(id: &str, private_ip: Option<&str>) -> Instance {
        Instance::builder()
            .instance_id(id)
            .set_private_ip_address(private_ip.map(str::to_string))
            .build()
    }

    #[test]
    fn assemble_prover_instances_preserves_ec2_and_elb_data() {
        let reservations = vec![reservation(vec![
            instance("i-001", Some("10.0.0.1")),
            instance("i-002", Some("10.0.0.2")),
            instance("i-003", Some("10.0.0.3")),
            instance("i-004", Some("10.0.0.4")),
        ])];
        let mut health_map = HashMap::from([
            ("i-001".to_string(), InstanceHealthStatus::Healthy),
            ("i-002".to_string(), InstanceHealthStatus::Initial),
            ("i-003".to_string(), InstanceHealthStatus::Unhealthy),
            ("i-004".to_string(), InstanceHealthStatus::Draining),
        ]);

        let instances = AwsTargetGroupDiscovery::assemble_prover_instances(
            &reservations,
            &mut health_map,
            9000,
        )
        .unwrap();

        assert!(health_map.is_empty());
        assert_eq!(instances.len(), 4);
        assert_eq!(instances[0].instance_id, "i-001");
        assert_eq!(instances[0].endpoint, Url::parse("http://10.0.0.1:9000").unwrap());
        assert_eq!(instances[0].health_status, InstanceHealthStatus::Healthy);
        assert_eq!(instances[1].instance_id, "i-002");
        assert_eq!(instances[1].endpoint, Url::parse("http://10.0.0.2:9000").unwrap());
        assert_eq!(instances[1].health_status, InstanceHealthStatus::Initial);
        assert_eq!(instances[2].health_status, InstanceHealthStatus::Unhealthy);
        assert_eq!(instances[3].health_status, InstanceHealthStatus::Draining);
    }

    #[test]
    fn assemble_prover_instances_returns_url_parse_error() {
        let reservations = vec![reservation(vec![instance("i-001", Some("bad host"))])];
        let mut health_map = HashMap::from([("i-001".to_string(), InstanceHealthStatus::Healthy)]);

        let err = AwsTargetGroupDiscovery::assemble_prover_instances(
            &reservations,
            &mut health_map,
            9000,
        )
        .unwrap_err();

        let RegistrarError::Discovery(source) = err else {
            panic!("expected discovery error");
        };
        assert!(source.downcast_ref::<url::ParseError>().is_some());
    }

    #[test]
    fn assemble_prover_instances_leaves_missing_ec2_data_in_health_map() {
        let reservations = vec![reservation(vec![
            instance("i-001", Some("10.0.0.1")),
            instance("i-002", None),
            instance("i-999", Some("10.0.0.9")),
        ])];
        let mut health_map = HashMap::from([
            ("i-001".to_string(), InstanceHealthStatus::Healthy),
            ("i-002".to_string(), InstanceHealthStatus::Initial),
            ("i-003".to_string(), InstanceHealthStatus::Draining),
        ]);

        let instances = AwsTargetGroupDiscovery::assemble_prover_instances(
            &reservations,
            &mut health_map,
            8000,
        )
        .unwrap();
        let mut missing_ids: Vec<_> = health_map.into_keys().collect();
        missing_ids.sort();

        assert_eq!(instances.len(), 1);
        assert_eq!(instances[0].instance_id, "i-001");
        assert_eq!(missing_ids, vec!["i-002", "i-003"]);
    }

    #[tokio::test]
    async fn fetch_reservations_paginates_next_token() {
        let mut seen_tokens = Vec::new();
        let reservations = AwsTargetGroupDiscovery::fetch_reservations_with_fallback(
            vec!["i-001".into(), "i-002".into(), "i-003".into()],
            |batch, token| {
                assert_eq!(batch, vec!["i-001", "i-002", "i-003"]);
                seen_tokens.push(token.clone());
                async move {
                    match token.as_deref() {
                        None => Ok(Some((
                            vec![reservation(vec![instance("i-001", Some("10.0.0.1"))])],
                            Some("page-2".into()),
                        ))),
                        Some("page-2") => Ok(Some((
                            vec![reservation(vec![instance("i-002", Some("10.0.0.2"))])],
                            Some("page-3".into()),
                        ))),
                        Some("page-3") => Ok(Some((
                            vec![reservation(vec![instance("i-003", Some("10.0.0.3"))])],
                            None,
                        ))),
                        other => panic!("unexpected next_token: {other:?}"),
                    }
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(seen_tokens, vec![None, Some("page-2".into()), Some("page-3".into())]);
        let ids: Vec<_> = reservations
            .iter()
            .flat_map(|r| r.instances())
            .filter_map(|i| i.instance_id())
            .collect();
        assert_eq!(ids, vec!["i-001", "i-002", "i-003"]);
    }

    #[tokio::test]
    async fn fetch_reservations_stops_on_duplicate_next_token() {
        let mut calls = 0;
        let reservations = AwsTargetGroupDiscovery::fetch_reservations_with_fallback(
            vec!["i-001".into()],
            |_batch, _token| {
                calls += 1;
                async move {
                    Ok(Some((
                        vec![reservation(vec![instance("i-001", Some("10.0.0.1"))])],
                        Some("same-token".into()),
                    )))
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(calls, 2);
        assert_eq!(reservations.len(), 2);
    }

    #[tokio::test]
    async fn fetch_reservations_bisects_not_found_and_resolves_healthy_targets() {
        let missing = ["i-002", "i-004"];
        let reservations = AwsTargetGroupDiscovery::fetch_reservations_with_fallback(
            vec!["i-001".into(), "i-002".into(), "i-003".into(), "i-004".into(), "i-005".into()],
            |batch, _token| async move {
                if batch.iter().any(|id| missing.contains(&id.as_str())) {
                    return Ok(None);
                }
                let found = batch
                    .into_iter()
                    .enumerate()
                    .map(|(idx, id)| instance(&id, Some(&format!("10.0.0.{}", idx + 1))))
                    .collect();
                Ok(Some((vec![reservation(found)], None)))
            },
        )
        .await
        .unwrap();

        let mut health_map = HashMap::from([
            ("i-001".to_string(), InstanceHealthStatus::Healthy),
            ("i-002".to_string(), InstanceHealthStatus::Draining),
            ("i-003".to_string(), InstanceHealthStatus::Healthy),
            ("i-004".to_string(), InstanceHealthStatus::Unhealthy),
            ("i-005".to_string(), InstanceHealthStatus::Initial),
        ]);
        let instances = AwsTargetGroupDiscovery::assemble_prover_instances(
            &reservations,
            &mut health_map,
            8000,
        )
        .unwrap();
        let mut resolved_ids: Vec<_> = instances.into_iter().map(|i| i.instance_id).collect();
        resolved_ids.sort();
        let mut unresolved_ids: Vec<_> = health_map.into_keys().collect();
        unresolved_ids.sort();

        assert_eq!(resolved_ids, vec!["i-001", "i-003", "i-005"]);
        assert_eq!(unresolved_ids, vec!["i-002", "i-004"]);
    }

    #[tokio::test]
    async fn fetch_reservations_propagates_non_not_found_errors() {
        let err = AwsTargetGroupDiscovery::fetch_reservations_with_fallback(
            vec!["i-001".into(), "i-002".into()],
            |_batch, _token| async {
                Err(RegistrarError::Discovery(Box::new(std::io::Error::other("throttled"))))
            },
        )
        .await
        .unwrap_err();

        assert!(matches!(err, RegistrarError::Discovery(_)));
    }

    #[test]
    fn is_instance_not_found_matches_only_expected_service_error_code() {
        let not_found = SdkError::service_error(
            DescribeInstancesError::generic(
                aws_sdk_ec2::error::ErrorMetadata::builder()
                    .code(INVALID_INSTANCE_ID_NOT_FOUND)
                    .build(),
            ),
            (),
        );
        let throttled = SdkError::service_error(
            DescribeInstancesError::generic(
                aws_sdk_ec2::error::ErrorMetadata::builder().code("RequestLimitExceeded").build(),
            ),
            (),
        );
        let dispatch: SdkError<DescribeInstancesError, ()> =
            SdkError::construction_failure(std::io::Error::other("boom"));

        assert!(AwsTargetGroupDiscovery::is_instance_not_found(&not_found));
        assert!(!AwsTargetGroupDiscovery::is_instance_not_found(&throttled));
        assert!(!AwsTargetGroupDiscovery::is_instance_not_found(&dispatch));
    }
}
