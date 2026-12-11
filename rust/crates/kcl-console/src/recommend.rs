//! FinOps recommendations per GCP bucket, from the Recommender API through
//! `gcloud recommender recommendations list`.
//!
//! The bucket recommenders answer per project only (organization and billing
//! account scopes are rejected), so this asks every project the gcp listing
//! found buckets in, at each of those buckets' locations and at `global`.
//! Only ACTIVE recommendations are kept, attached to the bucket they target.

use std::collections::BTreeSet;
use std::time::Duration;

use futures::stream::{self, StreamExt};
use serde_json::Value;

use crate::cloud;
use crate::model::{Bucket, Failure, Recommendation};

/// The Cost recommenders whose targets are buckets.
pub const RECOMMENDERS: &[&str] = &["google.storage.bucket.SoftDeleteRecommender"];

/// gcloud processes in flight at once.
const CONCURRENCY: usize = 8;
const MONTH_SECONDS: f64 = 30.0 * 86_400.0;
const STORAGE: &str = "//storage.googleapis.com/";

pub fn label() -> String {
    format!(
        "gcloud recommender recommendations list --recommender={}",
        RECOMMENDERS.join(",")
    )
}

/// One `recommendations list` call.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Call {
    pub project: String,
    pub location: String,
    pub recommender: &'static str,
}

/// Every (project, location, recommender) worth asking for these rows: the
/// locations of each project's GCP buckets, plus `global`.
pub fn calls(buckets: &[Bucket]) -> Vec<Call> {
    let mut places = BTreeSet::new();
    for bucket in buckets.iter().filter(|b| b.provider == "gcp") {
        let Some(project) = &bucket.account else {
            continue;
        };
        places.insert((project.as_str(), "global"));
        if let Some(region) = &bucket.region {
            places.insert((project.as_str(), region.as_str()));
        }
    }
    places
        .into_iter()
        .flat_map(|(project, location)| {
            RECOMMENDERS.iter().map(move |&recommender| Call {
                project: project.to_string(),
                location: location.to_string(),
                recommender,
            })
        })
        .collect()
}

/// What the calls found: `(bucket name, recommendation)` pairs, and the
/// calls that failed (one message each).
#[derive(Debug, Default)]
pub struct Outcome {
    pub found: Vec<(String, Recommendation)>,
    pub calls: usize,
    pub errors: Vec<String>,
}

/// Runs [`calls`] for these rows; `timeout` covers all of them.
pub async fn fetch(buckets: &[Bucket], timeout: Duration) -> Result<Outcome, Failure> {
    let calls = calls(buckets);
    if calls.is_empty() {
        return Err(Failure::Unavailable(
            "no GCP bucket with a known project: the gcp source lists them".into(),
        ));
    }
    let total = calls.len();
    let answers = stream::iter(calls)
        .map(|call| async move {
            let args = [
                "recommender".to_string(),
                "recommendations".to_string(),
                "list".to_string(),
                format!("--project={}", call.project),
                format!("--location={}", call.location),
                format!("--recommender={}", call.recommender),
                "--format=json".to_string(),
            ];
            let stdout = cloud::run("gcloud", &args, None).await?;
            parse(&call.project, &stdout).map_err(Failure::Error)
        })
        .buffer_unordered(CONCURRENCY)
        .collect::<Vec<_>>();
    let answers = tokio::time::timeout(timeout, answers)
        .await
        .map_err(|_| Failure::Error(format!("gcloud recommender timed out after {timeout:?}")))?;

    let mut outcome = Outcome {
        calls: total,
        ..Outcome::default()
    };
    for answer in answers {
        match answer {
            Ok(found) => outcome.found.extend(found),
            // Not on PATH fails every call alike: the gcp listing already says so.
            Err(Failure::Unavailable(why) | Failure::Error(why)) => outcome.errors.push(why),
        }
    }
    Ok(outcome)
}

/// One `recommendations list --format=json` answer: the ACTIVE
/// recommendations that target a bucket, with that bucket's name.
pub fn parse(project: &str, stdout: &[u8]) -> Result<Vec<(String, Recommendation)>, String> {
    if stdout.iter().all(u8::is_ascii_whitespace) {
        return Ok(Vec::new());
    }
    let value: Value = serde_json::from_slice(stdout)
        .map_err(|e| format!("unreadable gcloud recommender output: {e}"))?;
    let items = value.as_array().map(Vec::as_slice).unwrap_or_default();
    Ok(items
        .iter()
        .filter(|rec| rec["stateInfo"]["state"].as_str() == Some("ACTIVE"))
        .filter_map(|rec| Some((bucket_of(rec)?, recommendation(project, rec)?)))
        .collect())
}

fn recommendation(project: &str, rec: &Value) -> Option<Recommendation> {
    let id = text(&rec["name"])?;
    let recommender = id
        .split('/')
        .skip_while(|s| *s != "recommenders")
        .nth(1)
        .unwrap_or_default()
        .to_string();
    let (monthly_savings, currency) = monthly_savings(&rec["primaryImpact"]["costProjection"]);
    Some(Recommendation {
        recommender,
        subtype: text(&rec["recommenderSubtype"]),
        description: text(&rec["description"]),
        category: text(&rec["primaryImpact"]["category"]),
        priority: text(&rec["priority"]),
        monthly_savings,
        currency,
        console_url: format!(
            "https://console.cloud.google.com/home/recommendations?project={project}"
        ),
        id,
    })
}

/// The bucket a recommendation targets: `targetResources`, else
/// `content.overview.resourceName`, else the first operation's resource.
fn bucket_of(rec: &Value) -> Option<String> {
    let content = &rec["content"];
    let operations = content["operationGroups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|group| group["operations"].as_array().into_iter().flatten())
        .map(|operation| &operation["resource"]);
    rec["targetResources"]
        .as_array()
        .into_iter()
        .flatten()
        .chain(std::iter::once(&content["overview"]["resourceName"]))
        .chain(operations)
        .filter_map(Value::as_str)
        .find_map(bucket_name)
}

/// `//storage.googleapis.com/<bucket>` (Asset Inventory's form) or
/// `//storage.googleapis.com/projects/_/buckets/<bucket>`.
fn bucket_name(resource: &str) -> Option<String> {
    let path = resource.strip_prefix(STORAGE)?;
    let path = path.strip_prefix("projects/_/buckets/").unwrap_or(path);
    path.split('/')
        .next()
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

/// (savings per 30 days, currency) from `primaryImpact.costProjection`: its
/// cost is negative for a saving and covers `duration`, so it is negated and
/// rescaled to 30 days. `None` without a projection.
fn monthly_savings(projection: &Value) -> (Option<f64>, Option<String>) {
    let cost = &projection["cost"];
    let seconds = projection["duration"]
        .as_str()
        .and_then(|d| d.trim_end_matches('s').parse::<f64>().ok())
        .filter(|s| *s > 0.0);
    let currency = text(&cost["currencyCode"]);
    let Some(seconds) = seconds.filter(|_| cost.is_object()) else {
        return (None, currency);
    };
    let units = match &cost["units"] {
        Value::String(s) => s.parse::<f64>().unwrap_or_default(),
        other => other.as_f64().unwrap_or_default(),
    };
    let nanos = cost["nanos"].as_f64().unwrap_or_default();
    // + 0.0: no -0.0 for a zero projection.
    (
        Some(-(units + nanos / 1e9) * MONTH_SECONDS / seconds + 0.0),
        currency,
    )
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Source;

    fn gcs(name: &str, project: Option<&str>, region: Option<&str>) -> Bucket {
        Bucket {
            id: format!("gcp:{name}"),
            name: name.into(),
            provider: "gcp".into(),
            account: project.map(Into::into),
            region: region.map(Into::into),
            storage_class: None,
            created: None,
            url: None,
            console_url: None,
            seen_in: vec![Source::Gcp],
            composite: None,
            recommendations: Vec::new(),
        }
    }

    #[test]
    fn asks_each_project_at_its_bucket_locations_and_global() {
        let mut s3 = gcs("assets", Some("123456789012"), Some("eu-west-1"));
        s3.provider = "aws".into();
        let rows = [
            gcs("a", Some("shl-mgmt"), Some("me-west1")),
            gcs("b", Some("shl-mgmt"), Some("me-west1")),
            gcs("c", Some("shl-backup"), Some("europe-west1")),
            gcs("unconfirmed", None, Some("us")),
            s3,
        ];

        let places: Vec<_> = calls(&rows)
            .into_iter()
            .map(|c| (c.project, c.location))
            .collect();

        assert_eq!(
            places,
            [
                ("shl-backup", "europe-west1"),
                ("shl-backup", "global"),
                ("shl-mgmt", "global"),
                ("shl-mgmt", "me-west1")
            ]
            .map(|(p, l)| (p.to_string(), l.to_string()))
        );
    }

    #[test]
    fn active_recommendations_with_their_bucket_and_monthly_savings() {
        let found = parse(
            "shl-mgmt",
            br#"[
              {"name":"projects/123/locations/me-west1/recommenders/google.storage.bucket.SoftDeleteRecommender/recommendations/r1",
               "description":"Disable soft delete on bucket shl-mgmt-nx-cache","recommenderSubtype":"DISABLE_SOFT_DELETE",
               "priority":"P2","stateInfo":{"state":"ACTIVE"},
               "targetResources":["//storage.googleapis.com/projects/_/buckets/shl-mgmt-nx-cache"],
               "primaryImpact":{"category":"COST","costProjection":{"cost":{"currencyCode":"ILS","units":"-90","nanos":-500000000},"duration":"5184000s"}}},
              {"name":"projects/123/locations/me-west1/recommenders/google.storage.bucket.SoftDeleteRecommender/recommendations/r2",
               "recommenderSubtype":"ENABLE_SOFT_DELETE","stateInfo":{"state":"ACTIVE"},
               "content":{"operationGroups":[{"operations":[{"resource":"//storage.googleapis.com/shl-platform-manager"}]}]},
               "primaryImpact":{"category":"COST","costProjection":{"cost":{"currencyCode":"ILS","units":"3"},"duration":"2592000s"}}},
              {"name":"projects/123/locations/me-west1/recommenders/google.storage.bucket.SoftDeleteRecommender/recommendations/r3",
               "stateInfo":{"state":"DISMISSED"},"targetResources":["//storage.googleapis.com/shl-mgmt-nx-cache"]},
              {"name":"projects/123/locations/global/recommenders/x/recommendations/r4","stateInfo":{"state":"ACTIVE"},
               "targetResources":["//compute.googleapis.com/projects/p/zones/z/instances/i"]}
            ]"#,
        )
        .unwrap();

        assert_eq!(
            found.len(),
            2,
            "dismissed and non-bucket recommendations are dropped"
        );
        let (bucket, rec) = &found[0];
        assert_eq!(bucket, "shl-mgmt-nx-cache");
        assert_eq!(
            rec.recommender,
            "google.storage.bucket.SoftDeleteRecommender"
        );
        assert_eq!(rec.subtype.as_deref(), Some("DISABLE_SOFT_DELETE"));
        assert_eq!(rec.category.as_deref(), Some("COST"));
        assert_eq!(
            rec.monthly_savings,
            Some(45.25),
            "-90.5 over 60 days is 45.25 saved per 30"
        );
        assert_eq!(rec.currency.as_deref(), Some("ILS"));
        assert_eq!(
            rec.console_url,
            "https://console.cloud.google.com/home/recommendations?project=shl-mgmt"
        );

        let (bucket, rec) = &found[1];
        assert_eq!(bucket, "shl-platform-manager");
        assert_eq!(
            rec.monthly_savings,
            Some(-3.0),
            "enabling soft delete costs money"
        );
    }

    #[test]
    fn no_projection_is_no_savings() {
        let found = parse(
            "p",
            br#"[{"name":"n","stateInfo":{"state":"ACTIVE"},"targetResources":["//storage.googleapis.com/b"],
                  "primaryImpact":{"category":"SECURITY"}}]"#,
        )
        .unwrap();
        assert_eq!(
            (found[0].1.monthly_savings, found[0].1.currency.as_deref()),
            (None, None)
        );
        assert_eq!(parse("p", b"[]\n").unwrap(), Vec::new());
        assert!(parse("p", b"ERROR").is_err());
    }
}
