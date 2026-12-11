//! Buckets straight from the clouds, through each cloud's own CLI.
//!
//! The CLIs, not the SDKs: they already carry the operator's login (SSO,
//! `gcloud auth`, `az login`), profiles and regions, so the console needs no
//! credentials of its own and lists exactly what the person running it can.
//! GCP and Azure are asked through their org-wide inventories (Cloud Asset
//! Inventory, Azure Resource Graph), so one call covers every project or
//! subscription the login can see, not just the CLI's current one.

use std::io::ErrorKind;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

use crate::model::{Bucket, Failure, Source};

/// Storage accounts in every subscription the login can read, with the
/// subscription's display name joined in.
const AZURE_QUERY: &str = "Resources \
| where type =~ 'microsoft.storage/storageaccounts' \
| join kind=leftouter (ResourceContainers | where type =~ 'microsoft.resources/subscriptions' \
| project subscriptionId, subscription = name) on subscriptionId \
| project id, name, location, subscriptionId, subscription, sku = tostring(sku.name), \
accessTier = tostring(properties.accessTier), creationTime = tostring(properties.creationTime), \
blob = tostring(properties.primaryEndpoints.blob) \
| order by id asc";

const GCP_PROJECT_PREFIX: &str = "//cloudresourcemanager.googleapis.com/projects/";

/// The program and arguments that list one cloud's buckets as JSON.
///
/// `gcp_scope` is the Cloud Asset Inventory scope (`organizations/<id>`,
/// `folders/<id>`, `projects/<id>`); without it gcloud searches its
/// `core/project`.
pub fn command(source: Source, gcp_scope: Option<&str>) -> (&'static str, Vec<String>) {
    let (program, args): (&'static str, &[&str]) = match source {
        Source::Aws => ("aws", &["s3api", "list-buckets", "--output", "json"]),
        Source::Gcp => (
            "gcloud",
            &[
                "asset",
                "search-all-resources",
                "--asset-types=storage.googleapis.com/Bucket",
                // versionedResources carries the storage class; the rest is the row.
                "--read-mask=displayName,location,createTime,parentFullResourceName,versionedResources",
                "--format=json",
            ],
        ),
        // 1000 is Resource Graph's largest page; `list` follows skip tokens.
        Source::Azure => (
            "az",
            &[
                "graph",
                "query",
                "--graph-query",
                AZURE_QUERY,
                "--first",
                "1000",
                "--output",
                "json",
            ],
        ),
        Source::K8s | Source::Recommender => {
            unreachable!("{source} lists no buckets through a cloud CLI")
        }
    };
    let mut args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    if let (Source::Gcp, Some(scope)) = (source, gcp_scope) {
        args.push(format!("--scope={scope}"));
    }
    (program, args)
}

pub fn label(source: Source, gcp_scope: Option<&str>) -> String {
    let (program, args) = command(source, gcp_scope);
    format!("{program} {}", args.join(" "))
}

/// One CLI answer: its rows and, for a paged listing, where the next page starts.
#[derive(Debug, PartialEq)]
pub struct Page {
    pub rows: Vec<Bucket>,
    pub next: Option<String>,
}

/// Every page of one cloud's listing; `timeout` covers all of them.
pub async fn list(
    source: Source,
    gcp_scope: Option<&str>,
    timeout: Duration,
) -> Result<Vec<Bucket>, Failure> {
    let (program, args) = command(source, gcp_scope);
    let pages = async {
        let mut rows = Vec::new();
        let mut skip_token: Option<String> = None;
        loop {
            let stdout = run(program, &args, skip_token.as_deref()).await?;
            let page = parse(source, &stdout).map_err(Failure::Error)?;
            rows.extend(page.rows);
            match page.next {
                Some(token) => skip_token = Some(token),
                None => return Ok(rows),
            }
        }
    };
    tokio::time::timeout(timeout, pages)
        .await
        .unwrap_or_else(|_| {
            Err(Failure::Error(format!(
                "{program} timed out after {timeout:?}"
            )))
        })
}

/// One CLI call's stdout; `skip_token` continues a paged `az graph query`.
pub(crate) async fn run(
    program: &str,
    args: &[String],
    skip_token: Option<&str>,
) -> Result<Vec<u8>, Failure> {
    let output = Command::new(program)
        .args(args)
        .args(
            skip_token
                .map(|token| ["--skip-token", token])
                .into_iter()
                .flatten(),
        )
        // Never wait on a login or a pager: fail and say so instead.
        .env("CLOUDSDK_CORE_DISABLE_PROMPTS", "1")
        .env("AWS_PAGER", "")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => Failure::Unavailable(format!("`{program}` is not on PATH")),
            _ => Failure::Error(format!("running {program}: {e}")),
        })?;
    if !output.status.success() {
        return Err(Failure::Error(first_line(&output.stderr).unwrap_or_else(
            || format!("{program} exited with {}", output.status),
        )));
    }
    Ok(output.stdout)
}

pub fn parse(source: Source, stdout: &[u8]) -> Result<Page, String> {
    if stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Page {
            rows: Vec::new(),
            next: None,
        });
    }
    let value: Value =
        serde_json::from_slice(stdout).map_err(|e| format!("unreadable {source} output: {e}"))?;
    let (items, next) = match source {
        Source::Aws => (&value["Buckets"], None),
        Source::Azure => (&value["data"], text(&value["skip_token"])),
        _ => (&value, None),
    };
    let items = items.as_array().map(Vec::as_slice).unwrap_or_default();
    let rows = items
        .iter()
        .filter_map(|item| match source {
            Source::Aws => aws(item),
            Source::Gcp => gcp(item),
            Source::Azure => azure(item),
            Source::K8s | Source::Recommender => None,
        })
        .collect();
    Ok(Page { rows, next })
}

/// `aws s3api list-buckets`: `Name`, `CreationDate`, and `BucketRegion`
/// (CLI v2.22+). One account per profile, so rows carry no account.
fn aws(item: &Value) -> Option<Bucket> {
    let name = text(&item["Name"])?;
    let region = text(&item["BucketRegion"]);
    let console = match &region {
        Some(region) => {
            format!("https://s3.console.aws.amazon.com/s3/buckets/{name}?region={region}")
        }
        None => format!("https://s3.console.aws.amazon.com/s3/buckets/{name}"),
    };
    Some(Bucket {
        id: format!("aws:{name}"),
        url: Some(format!("s3://{name}")),
        console_url: Some(console),
        account: None,
        region,
        storage_class: None,
        created: text(&item["CreationDate"]),
        name,
        provider: "aws".into(),
        seen_in: vec![Source::Aws],
        composite: None,
        recommendations: Vec::new(),
    })
}

/// `gcloud asset search-all-resources` over `storage.googleapis.com/Bucket`:
/// `displayName`, `location`, `createTime`, the owning project's ID in
/// `parentFullResourceName`, and the bucket resource itself (storage class)
/// in `versionedResources`.
fn gcp(item: &Value) -> Option<Bucket> {
    let name = text(&item["displayName"])?;
    let project = text(&item["parentFullResourceName"])
        .and_then(|parent| parent.strip_prefix(GCP_PROJECT_PREFIX).map(str::to_string));
    let console = match &project {
        Some(project) => {
            format!("https://console.cloud.google.com/storage/browser/{name}?project={project}")
        }
        None => format!("https://console.cloud.google.com/storage/browser/{name}"),
    };
    Some(Bucket {
        id: format!("gcp:{name}"),
        account: project,
        region: text(&item["location"]).map(|l| l.to_lowercase()),
        storage_class: text(&item["versionedResources"][0]["resource"]["storageClass"]),
        created: text(&item["createTime"]),
        url: Some(format!("gs://{name}")),
        console_url: Some(console),
        name,
        provider: "gcp".into(),
        seen_in: vec![Source::Gcp],
        composite: None,
        recommendations: Vec::new(),
    })
}

/// A row of [`AZURE_QUERY`]: the Azure backend of the Bucket XRD is a
/// storage account, so that is the unit listed. `accessTier` is the closest
/// thing to a storage class; premium accounts have none and fall back to
/// the SKU.
fn azure(item: &Value) -> Option<Bucket> {
    let name = text(&item["name"])?;
    Some(Bucket {
        id: format!("azure:{name}"),
        account: text(&item["subscription"]).or_else(|| text(&item["subscriptionId"])),
        region: text(&item["location"]),
        storage_class: text(&item["accessTier"]).or_else(|| text(&item["sku"])),
        created: text(&item["creationTime"]),
        url: text(&item["blob"]),
        console_url: text(&item["id"]).map(|id| format!("https://portal.azure.com/#resource{id}")),
        name,
        provider: "azure".into(),
        seen_in: vec![Source::Azure],
        composite: None,
        recommendations: Vec::new(),
    })
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

/// The CLIs put the actionable part first (`ERROR: … Please run gcloud auth
/// login`, `An error occurred (ExpiredToken) …`).
fn first_line(stderr: &[u8]) -> Option<String> {
    String::from_utf8_lossy(stderr)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(300).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aws_listing() {
        let rows = parse(
            Source::Aws,
            br#"{"Buckets":[
                {"Name":"assets","CreationDate":"2024-05-05T00:00:00+00:00","BucketRegion":"eu-west-1"},
                {"Name":"legacy","CreationDate":"2019-01-01T00:00:00+00:00"}
            ],"Owner":{"ID":"x"}}"#,
        )
        .unwrap()
        .rows;

        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].region.as_deref(), Some("eu-west-1"));
        assert_eq!(
            rows[0].console_url.as_deref(),
            Some("https://s3.console.aws.amazon.com/s3/buckets/assets?region=eu-west-1")
        );
        assert_eq!(rows[1].region, None);
        assert_eq!(rows[1].url.as_deref(), Some("s3://legacy"));
    }

    #[test]
    fn gcp_listing_spans_projects() {
        let rows = parse(
            Source::Gcp,
            br#"[
              {"displayName":"shl-mgmt-dr-velero","location":"europe-west1","createTime":"2026-12-05T07:14:53Z",
               "parentFullResourceName":"//cloudresourcemanager.googleapis.com/projects/shl-backup",
               "versionedResources":[{"resource":{"storageClass":"STANDARD","location":"EUROPE-WEST1"},"version":"v1"}]},
              {"displayName":"shl-observability-org-audit","location":"me-west1",
               "parentFullResourceName":"//cloudresourcemanager.googleapis.com/projects/shl-observability",
               "versionedResources":[{"resource":{"storageClass":"COLDLINE"},"version":"v1"}]},
              {"displayName":"no-mask","location":"US"}
            ]"#,
        )
        .unwrap()
        .rows;

        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].account.as_deref(), Some("shl-backup"));
        assert_eq!(rows[0].region.as_deref(), Some("europe-west1"));
        assert_eq!(rows[0].storage_class.as_deref(), Some("STANDARD"));
        assert_eq!(rows[0].url.as_deref(), Some("gs://shl-mgmt-dr-velero"));
        assert_eq!(
            rows[0].console_url.as_deref(),
            Some(
                "https://console.cloud.google.com/storage/browser/shl-mgmt-dr-velero?project=shl-backup"
            )
        );
        assert_eq!(rows[1].account.as_deref(), Some("shl-observability"));
        assert_eq!(rows[1].storage_class.as_deref(), Some("COLDLINE"));
        assert_eq!(
            (rows[2].account.as_deref(), rows[2].storage_class.as_deref()),
            (None, None)
        );
        assert_eq!(rows[2].region.as_deref(), Some("us"));
    }

    #[test]
    fn gcp_scope_is_passed_only_when_set() {
        let (_, args) = command(Source::Gcp, Some("organizations/231525148429"));
        assert_eq!(
            args.last().map(String::as_str),
            Some("--scope=organizations/231525148429")
        );
        let (_, args) = command(Source::Gcp, None);
        assert!(!args.iter().any(|arg| arg.starts_with("--scope")));
        let (_, args) = command(Source::Azure, Some("organizations/1"));
        assert!(!args.iter().any(|arg| arg.starts_with("--scope")));
    }

    #[test]
    fn azure_graph_page() {
        let page = parse(
            Source::Azure,
            br#"{"count":2,"total_records":3,"skip_token":"ew0KICAiJGlkIjogIjEiLA0K",
                 "data":[
                   {"name":"releaseartifactsaz","location":"westeurope","accessTier":"Hot","sku":"Standard_LRS",
                    "creationTime":"2026-03-01T00:00:00Z","blob":"https://releaseartifactsaz.blob.core.windows.net/",
                    "subscriptionId":"0000-1","subscription":"platform-prod",
                    "id":"/subscriptions/0000-1/resourceGroups/rg/providers/Microsoft.Storage/storageAccounts/releaseartifactsaz"},
                   {"name":"premiumfiles","location":"eastus","accessTier":"","sku":"Premium_LRS",
                    "subscriptionId":"0000-2","subscription":"","id":""}
                 ]}"#,
        )
        .unwrap();

        assert_eq!(page.next.as_deref(), Some("ew0KICAiJGlkIjogIjEiLA0K"));
        let rows = page.rows;
        assert_eq!(rows[0].account.as_deref(), Some("platform-prod"));
        assert_eq!(rows[0].storage_class.as_deref(), Some("Hot"));
        assert_eq!(
            rows[0].url.as_deref(),
            Some("https://releaseartifactsaz.blob.core.windows.net/")
        );
        assert_eq!(
            rows[0].console_url.as_deref(),
            Some(
                "https://portal.azure.com/#resource/subscriptions/0000-1/resourceGroups/rg/providers/Microsoft.Storage/storageAccounts/releaseartifactsaz"
            )
        );
        assert_eq!(
            rows[1].account.as_deref(),
            Some("0000-2"),
            "subscription id when the name is not visible"
        );
        assert_eq!(rows[1].storage_class.as_deref(), Some("Premium_LRS"));
        assert_eq!(rows[1].console_url, None);
    }

    #[test]
    fn azure_last_page_has_no_next() {
        let page = parse(
            Source::Azure,
            br#"{"count":0,"total_records":0,"skip_token":null,"data":[]}"#,
        )
        .unwrap();
        assert_eq!(
            page,
            Page {
                rows: Vec::new(),
                next: None
            }
        );
    }

    #[test]
    fn empty_output_is_no_buckets() {
        assert_eq!(
            parse(Source::Gcp, b"\n").unwrap(),
            Page {
                rows: Vec::new(),
                next: None
            }
        );
        assert!(parse(Source::Aws, b"not json").is_err());
    }
}
