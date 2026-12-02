use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDate, NaiveDateTime, SecondsFormat};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    exercise_metadata,
    lyfta::{LyftaClient, Request, numeric_id},
};

pub async fn comparable_sets(
    client: &LyftaClient,
    args: Map<String, Value>,
    cancellation: &CancellationToken,
) -> Result<Value, String> {
    let target = args["target_exercise_id"].as_u64().unwrap();
    let ids: HashSet<_> = args["comparable_exercise_ids"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_u64)
        .filter(|id| *id != target)
        .collect();
    let history = read_sets(
        client,
        &ids,
        args.get("from").and_then(Value::as_str),
        cancellation,
    )
    .await?;
    let limit = args["sets_per_exercise"].as_u64().unwrap() as usize;
    let mut counts = HashMap::new();
    let sources: Vec<_> = history
        .into_iter()
        .filter(|set| {
            // A set without a unit can be read, but cannot support a numeric estimate.
            let count = counts
                .entry(set["exercise_id"].as_u64().unwrap())
                .or_insert(0);
            *count += 1;
            *count <= limit
        })
        .collect();
    Ok(json!({
        "target_exercise_id": target,
        "status": if sources.iter().any(|set| !set["unit"].is_null() && nonnegative(&set["weight"]).is_some_and(|weight| weight > 0.0)) { "evidence_available" } else { "no_comparable_sets" },
        "source_sets": sources,
        "guidance": "Check the movement, equipment, load basis, target reps and RIR yourself. Treat any chosen load as a first-session estimate. If the available sets cannot support an estimate, leave the weight blank and suggest a light trial set."
    }))
}

pub async fn read_sets(
    client: &LyftaClient,
    ids: &HashSet<u64>,
    from: Option<&str>,
    cancellation: &CancellationToken,
) -> Result<Vec<Value>, String> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let metadata: HashMap<_, _> = client
        .performed_exercises(cancellation)
        .await?
        .into_iter()
        .filter_map(|item| Some((numeric_id(&item["id"])?, item)))
        .collect();
    let mut sets = Vec::new();
    let mut seen = HashSet::new();
    for page in 1.. {
        let mut query = vec![
            ("limit".into(), "100".into()),
            ("page".into(), page.to_string()),
        ];
        if let Some(from) = from {
            query.push(("from".into(), from.into()));
        }
        let response = client
            .request(
                "/api/v1/workouts",
                Request::Read(query),
                cancellation.clone(),
            )
            .await?;
        let workouts = response["workouts"]
            .as_array()
            .ok_or("Lyfta returned no workout list.")?;
        let pages =
            numeric_id(&response["total_pages"]).ok_or("Lyfta returned no workout page count.")?;
        if !workouts.is_empty() && numeric_id(&response["current_page"]) != Some(page) {
            return Err("Lyfta returned an unexpected workout page.".into());
        }
        for workout in workouts {
            let Some(workout_id) = numeric_id(&workout["id"]) else {
                continue;
            };
            let Some(date) = workout["workout_perform_date"].as_str() else {
                continue;
            };
            let Some(timestamp) = workout_timestamp(date) else {
                continue;
            };
            for exercise in workout["exercises"].as_array().into_iter().flatten() {
                let Some(id) = numeric_id(&exercise["exercise_id"]).filter(|id| ids.contains(id))
                else {
                    continue;
                };
                let item = metadata.get(&id).unwrap_or(exercise);
                let labels = exercise_metadata::labels(item, exercise);
                for (index, set) in exercise["sets"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    let Some(weight) = nonnegative(&set["weight"]) else {
                        continue;
                    };
                    let Some(reps) = numeric_id(&set["reps"]).filter(|count| *count > 0) else {
                        continue;
                    };
                    let Some(set_id) = set["id"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| set["id"].as_u64().map(|id| id.to_string()))
                    else {
                        continue;
                    };
                    if set_id.is_empty() {
                        continue;
                    }
                    let reference = format!("{workout_id}/{id}/{set_id}");
                    if !seen.insert(reference.clone()) {
                        continue;
                    }
                    let unit = [
                        ("set", &set["weight_unit"]),
                        ("exercise", &exercise["weight_unit"]),
                        ("workout", &workout["weight_unit"]),
                    ]
                    .into_iter()
                    .find_map(|(level, value)| known_unit(value).map(|unit| (level, unit)));
                    let basis = [
                        &set["weight_basis"],
                        &exercise["weight_basis"],
                        &item["weight_basis"],
                    ]
                    .into_iter()
                    .find_map(|value| value.as_str())
                    .filter(|basis| matches!(*basis, "per_hand" | "total"));
                    let mut source = labels.clone();
                    source.extend(Map::from_iter([
                        ("ref".into(), json!(reference)),
                        ("workout_id".into(), json!(workout_id)),
                        ("exercise_id".into(), json!(id)),
                        (
                            "name".into(),
                            json!(
                                exercise["excercise_name"]
                                    .as_str()
                                    .or_else(|| item["name"].as_str())
                            ),
                        ),
                        ("weight".into(), json!(weight)),
                        ("unit".into(), json!(unit.map(|(_, unit)| unit))),
                        (
                            "unit_source".into(),
                            json!(unit.map_or("unconfirmed", |(level, _)| level)),
                        ),
                        (
                            "completion_evidence".into(),
                            json!(if set["is_completed"] == true {
                                Some("lyfta_flag")
                            } else {
                                None
                            }),
                        ),
                        ("load_basis".into(), json!(basis.unwrap_or("unknown"))),
                        ("reps".into(), json!(reps)),
                        ("date".into(), json!(date)),
                        (
                            "workout_time".into(),
                            workout_time(&workout["workout_perform_date"]),
                        ),
                        ("rir".into(), json!(nonnegative(&set["rir"]))),
                    ]));
                    sets.push(((timestamp, workout_id, index), Value::Object(source)));
                }
            }
        }
        if page >= pages {
            break;
        }
    }
    confirm_from_progress(client, &mut sets, cancellation).await;
    sets.sort_by_key(|set| std::cmp::Reverse(set.0));
    Ok(sets
        .into_iter()
        .map(|(_, set)| set)
        .filter(|set| !set["completion_evidence"].is_null())
        .collect())
}

type HistoricalSet = ((i64, u64, usize), Value);

async fn confirm_from_progress(
    client: &LyftaClient,
    sets: &mut [HistoricalSet],
    cancellation: &CancellationToken,
) {
    let mut by_exercise: HashMap<u64, Vec<usize>> = HashMap::new();
    for (index, (_, set)) in sets.iter().enumerate() {
        by_exercise
            .entry(set["exercise_id"].as_u64().unwrap())
            .or_default()
            .push(index);
    }
    let today = std::time::SystemTime::now();
    let today = DateTime::<chrono::Utc>::from(today).date_naive();
    for (exercise, indices) in by_exercise {
        let earliest = indices
            .iter()
            .copied()
            .filter(|&index| {
                let set = &sets[index].1;
                (set["completion_evidence"].is_null() || set["unit"].is_null())
                    && set["weight"].as_f64().is_some_and(|weight| weight > 0.0)
            })
            .map(|index| progress_day(sets[index].0.0))
            .min();
        let Some(earliest) = earliest else { continue };
        let duration = (today.signed_duration_since(earliest).num_days() + 2).max(1);
        let Ok(progress) = client
            .request(
                "/api/v1/exercises/progress",
                Request::Read(vec![
                    ("exercise_id".into(), exercise.to_string()),
                    ("duration".into(), duration.to_string()),
                ]),
                cancellation.clone(),
            )
            .await
        else {
            continue;
        };
        let unit = known_unit(&progress["weight_unit"]);
        for result in progress["data"].as_array().into_iter().flatten() {
            let date = result["date"]
                .as_str()
                .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok());
            let weight = nonnegative(&result["best_weight"]).filter(|weight| *weight > 0.0);
            let reps = numeric_id(&result["best_reps"]).filter(|reps| *reps > 0);
            let (Some(date), Some(weight), Some(reps)) = (date, weight, reps) else {
                continue;
            };
            let mut matching = indices.iter().copied().filter(|&index| {
                let set = &sets[index].1;
                progress_day(sets[index].0.0) == date
                    && set["weight"].as_f64() == Some(weight)
                    && set["reps"].as_u64() == Some(reps)
                    && (unit.is_none()
                        || set["unit"].as_str().is_none_or(|value| Some(value) == unit))
            });
            let Some(index) = matching.next().filter(|_| matching.next().is_none()) else {
                continue;
            };
            let set = &mut sets[index].1;
            if set["completion_evidence"].is_null() {
                set["completion_evidence"] = json!("exercise_progress");
            }
            if set["unit"].is_null()
                && let Some(unit) = unit
            {
                set["unit"] = json!(unit);
                set["unit_source"] = json!("exercise_progress");
            }
        }
    }
}

fn progress_day(timestamp: i64) -> NaiveDate {
    DateTime::from_timestamp_millis(timestamp)
        .unwrap()
        .date_naive()
}

pub fn known_unit(value: &Value) -> Option<&str> {
    value.as_str().filter(|unit| matches!(*unit, "kg" | "lb"))
}

pub fn workout_time(value: &Value) -> Value {
    match value.as_str() {
        Some(raw) if let Ok(instant) = DateTime::parse_from_rfc3339(raw) => json!({
            "status":"confirmed", "timestamp":instant.to_rfc3339_opts(SecondsFormat::AutoSi, true),
        }),
        Some(raw) if let Some(time) = naive_workout_time(raw) => json!({
            "status":"timezone_unconfirmed",
            "reported":raw,
            "assumed_utc_timestamp":time.and_utc().to_rfc3339_opts(SecondsFormat::AutoSi, true),
        }),
        Some(raw) if NaiveDate::parse_from_str(raw, "%Y-%m-%d").is_ok() => {
            json!({"status":"date_only", "reported":raw})
        }
        Some(raw) => json!({"status":"unconfirmed", "reported":raw}),
        None => json!({"status":"unavailable"}),
    }
}

fn workout_timestamp(date: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|date| date.timestamp_millis())
        .or_else(|| naive_workout_time(date).map(|date| date.and_utc().timestamp_millis()))
        .or_else(|| {
            NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
                .map(|date| date.and_utc().timestamp_millis())
        })
}

fn naive_workout_time(value: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(&value.replace(' ', "T"), "%Y-%m-%dT%H:%M:%S%.f").ok()
}

pub fn nonnegative(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .filter(|number| number.is_finite() && *number >= 0.0)
}
