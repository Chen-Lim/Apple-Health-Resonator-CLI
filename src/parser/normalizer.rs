use anyhow::{anyhow, Result};

use crate::domain::{ParsedEntity, RawRecord, RawWorkout, Record, Workout};
use crate::infra::hashing::sha256_hex;
use crate::infra::time::parse_apple_health_datetime;

const DEDUPE_SEP: &str = "\x1f";

pub fn normalize_record(raw: RawRecord) -> Result<Record> {
    let record_type = required(raw.record_type, "record type")?;
    let start_date = parse_apple_health_datetime(&required(raw.start_date, "record startDate")?)?;
    let end_date = parse_apple_health_datetime(&required(raw.end_date, "record endDate")?)?;
    let creation_date = normalize_optional_datetime(raw.creation_date)?;
    let value_text =
        non_empty_trimmed(raw.value).map(|value| normalize_category_value(&record_type, value));
    let value_num = value_text.as_deref().and_then(parse_finite_f64);
    let unit = non_empty_trimmed(raw.unit);
    let source_name = non_empty_trimmed(raw.source_name);
    let source_version = non_empty_trimmed(raw.source_version);
    let device = non_empty_trimmed(raw.device);

    let value_key = match value_num {
        Some(num) => canonical_f64(num),
        None => value_text.clone().unwrap_or_default(),
    };

    let dedupe_key = sha256_hex(
        &[
            record_type.as_str(),
            source_name.as_deref().unwrap_or(""),
            start_date.as_str(),
            end_date.as_str(),
            value_key.as_str(),
            unit.as_deref().unwrap_or(""),
        ]
        .join(DEDUPE_SEP),
    );

    Ok(Record {
        record_type,
        value_text,
        value_num,
        unit,
        source_name,
        source_version,
        device,
        creation_date,
        start_date,
        end_date,
        dedupe_key,
    })
}

pub fn normalize_workout(raw: RawWorkout) -> Result<Workout> {
    let workout_type = required(raw.workout_type, "workout type")?;
    let start_date = parse_apple_health_datetime(&required(raw.start_date, "workout startDate")?)?;
    let end_date = parse_apple_health_datetime(&required(raw.end_date, "workout endDate")?)?;
    let creation_date = normalize_optional_datetime(raw.creation_date)?;
    let raw_duration = raw.duration.as_deref().and_then(parse_finite_f64);
    let raw_duration_unit = non_empty_trimmed(raw.duration_unit);
    let (duration, duration_unit) = normalize_duration(raw_duration, raw_duration_unit);

    let raw_distance = raw.total_distance.as_deref().and_then(parse_finite_f64);
    let raw_distance_unit = non_empty_trimmed(raw.total_distance_unit);
    let (total_distance, total_distance_unit) = normalize_distance(raw_distance, raw_distance_unit);

    let raw_energy = raw
        .total_energy_burned
        .as_deref()
        .and_then(parse_finite_f64);
    let raw_energy_unit = non_empty_trimmed(raw.total_energy_burned_unit);
    let (total_energy_burned, total_energy_burned_unit) =
        normalize_energy(raw_energy, raw_energy_unit);

    let source_name = non_empty_trimmed(raw.source_name);

    // Key workouts on their discrete identity fields rather than floating-point
    // duration, because XML (minutes rounded to 3 decimals) and CSV (seconds)
    // can land on opposite sides of any rounding boundary for the same workout.
    let dedupe_key = sha256_hex(
        &[
            workout_type.as_str(),
            source_name.as_deref().unwrap_or(""),
            start_date.as_str(),
            end_date.as_str(),
        ]
        .join(DEDUPE_SEP),
    );

    Ok(Workout {
        workout_type,
        duration,
        duration_unit,
        total_distance,
        total_distance_unit,
        total_energy_burned,
        total_energy_burned_unit,
        source_name,
        creation_date,
        start_date,
        end_date,
        dedupe_key,
    })
}

pub fn normalize(entity: crate::parser::extractor::ExtractedRaw) -> Result<ParsedEntity> {
    match entity {
        crate::parser::extractor::ExtractedRaw::Record(raw) => {
            Ok(ParsedEntity::Record(normalize_record(raw)?))
        }
        crate::parser::extractor::ExtractedRaw::Workout(raw) => {
            Ok(ParsedEntity::Workout(normalize_workout(raw)?))
        }
    }
}

fn required(value: Option<String>, label: &str) -> Result<String> {
    non_empty_trimmed(value).ok_or_else(|| anyhow!("missing {label}"))
}

fn non_empty_trimmed(value: Option<String>) -> Option<String> {
    value.and_then(|v| {
        let trimmed = v.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    })
}

fn parse_finite_f64(raw: &str) -> Option<f64> {
    raw.trim()
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite())
        .map(normalize_zero)
}

fn normalize_zero(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

fn canonical_f64(v: f64) -> String {
    normalize_zero(v).to_string()
}

fn scale_finite(value: Option<f64>, factor: f64) -> Option<f64> {
    value
        .map(|v| v * factor)
        .filter(|v| v.is_finite())
        .map(normalize_zero)
}

fn divide_finite(value: Option<f64>, divisor: f64) -> Option<f64> {
    value
        .map(|v| v / divisor)
        .filter(|v| v.is_finite())
        .map(normalize_zero)
}

fn normalize_duration(value: Option<f64>, unit: Option<String>) -> (Option<f64>, Option<String>) {
    let Some(raw_unit) = unit else {
        return (value, None);
    };
    match raw_unit.to_ascii_lowercase().as_str() {
        "min" | "mins" | "minute" | "minutes" => (value, Some("min".to_string())),
        "s" | "sec" | "secs" | "second" | "seconds" => {
            (divide_finite(value, 60.0), Some("min".to_string()))
        }
        "h" | "hr" | "hrs" | "hour" | "hours" => {
            (scale_finite(value, 60.0), Some("min".to_string()))
        }
        "ms" | "msec" | "millisecond" | "milliseconds" => {
            (divide_finite(value, 60_000.0), Some("min".to_string()))
        }
        _ => (value, Some(raw_unit)),
    }
}

fn normalize_distance(value: Option<f64>, unit: Option<String>) -> (Option<f64>, Option<String>) {
    let Some(raw_unit) = unit else {
        return (value, None);
    };
    match raw_unit.to_ascii_lowercase().as_str() {
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => {
            (value, Some("km".to_string()))
        }
        "m" | "meter" | "meters" | "metre" | "metres" => {
            (divide_finite(value, 1_000.0), Some("km".to_string()))
        }
        "mi" | "mile" | "miles" => (scale_finite(value, 1.609_344), Some("km".to_string())),
        "yd" | "yard" | "yards" => (scale_finite(value, 0.000_914_4), Some("km".to_string())),
        "ft" | "foot" | "feet" => (scale_finite(value, 0.000_304_8), Some("km".to_string())),
        _ => (value, Some(raw_unit)),
    }
}

fn normalize_energy(value: Option<f64>, unit: Option<String>) -> (Option<f64>, Option<String>) {
    let Some(raw_unit) = unit else {
        return (value, None);
    };
    // Distinguish dietary Calorie ("Cal" == 1 kcal) from small gram-calorie ("cal" == 1/1000 kcal).
    if raw_unit == "Cal" {
        return (value, Some("kcal".to_string()));
    }
    if raw_unit == "cal" {
        return (divide_finite(value, 1_000.0), Some("kcal".to_string()));
    }
    match raw_unit.to_ascii_lowercase().as_str() {
        "kcal" | "kilocalorie" | "kilocalories" => (value, Some("kcal".to_string())),
        "kj" | "kilojoule" | "kilojoules" => {
            (divide_finite(value, 4.184), Some("kcal".to_string()))
        }
        "j" | "joule" | "joules" => (divide_finite(value, 4_184.0), Some("kcal".to_string())),
        _ => (value, Some(raw_unit)),
    }
}

fn normalize_category_value(record_type: &str, value: String) -> String {
    if !record_type.starts_with("HKCategoryTypeIdentifier") || value.starts_with("HKCategoryValue")
    {
        return value;
    }

    let lower = value.to_ascii_lowercase();
    let mapped = match record_type {
        "HKCategoryTypeIdentifierAppleStandHour" => match lower.as_str() {
            "stood" => Some("HKCategoryValueAppleStandHourStood"),
            "idle" => Some("HKCategoryValueAppleStandHourIdle"),
            _ => None,
        },
        "HKCategoryTypeIdentifierSleepAnalysis" => match lower.as_str() {
            "inbed" => Some("HKCategoryValueSleepAnalysisInBed"),
            "awake" => Some("HKCategoryValueSleepAnalysisAwake"),
            "asleep" | "asleepunspecified" => Some("HKCategoryValueSleepAnalysisAsleepUnspecified"),
            "asleepcore" => Some("HKCategoryValueSleepAnalysisAsleepCore"),
            "asleepdeep" => Some("HKCategoryValueSleepAnalysisAsleepDeep"),
            "asleeprem" => Some("HKCategoryValueSleepAnalysisAsleepREM"),
            _ => None,
        },
        "HKCategoryTypeIdentifierMenstrualFlow" => match lower.as_str() {
            "unspecified" => Some("HKCategoryValueMenstrualFlowUnspecified"),
            "light" => Some("HKCategoryValueMenstrualFlowLight"),
            "medium" => Some("HKCategoryValueMenstrualFlowMedium"),
            "heavy" => Some("HKCategoryValueMenstrualFlowHeavy"),
            "none" => Some("HKCategoryValueMenstrualFlowNone"),
            _ => None,
        },
        _ => None,
    };

    if let Some(canonical) = mapped {
        return canonical.to_string();
    }
    if lower == "notapplicable" {
        return "HKCategoryValueNotApplicable".to_string();
    }
    value
}

fn normalize_optional_datetime(value: Option<String>) -> Result<Option<String>> {
    non_empty_trimmed(value)
        .map(|value| parse_apple_health_datetime(&value))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn normalizes_workout_duration_distance_and_energy_units() {
        let w_sec = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeSwimming".into()),
            duration: Some("1589.16".into()),
            duration_unit: Some("sec".into()),
            total_distance: Some("800".into()),
            total_distance_unit: Some("m".into()),
            total_energy_burned: Some("418.4".into()),
            total_energy_burned_unit: Some("kJ".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-04-02 05:36:25 +0000".into()),
            end_date: Some("2026-04-02 06:02:54 +0000".into()),
            ..Default::default()
        })
        .unwrap();

        assert!(approx_eq(w_sec.duration.unwrap(), 26.486));
        assert_eq!(w_sec.duration_unit.as_deref(), Some("min"));
        assert!(approx_eq(w_sec.total_distance.unwrap(), 0.8));
        assert_eq!(w_sec.total_distance_unit.as_deref(), Some("km"));
        assert!(approx_eq(w_sec.total_energy_burned.unwrap(), 100.0));
        assert_eq!(w_sec.total_energy_burned_unit.as_deref(), Some("kcal"));

        // Hours, miles, yards, Cal vs cal, J
        let w_imp = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeRunning".into()),
            duration: Some("1.5".into()),
            duration_unit: Some("hr".into()),
            total_distance: Some("2".into()),
            total_distance_unit: Some("mi".into()),
            total_energy_burned: Some("500".into()),
            total_energy_burned_unit: Some("Cal".into()),
            source_name: Some("Watch".into()),
            start_date: Some("2026-04-02 05:00:00 +0000".into()),
            end_date: Some("2026-04-02 06:30:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert!(approx_eq(w_imp.duration.unwrap(), 90.0));
        assert_eq!(w_imp.duration_unit.as_deref(), Some("min"));
        assert!(approx_eq(w_imp.total_distance.unwrap(), 3.218688));
        assert_eq!(w_imp.total_distance_unit.as_deref(), Some("km"));
        assert!(approx_eq(w_imp.total_energy_burned.unwrap(), 500.0));
        assert_eq!(w_imp.total_energy_burned_unit.as_deref(), Some("kcal"));

        let w_small_cal = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeWalking".into()),
            duration: Some("10".into()),
            duration_unit: Some("min".into()),
            total_distance: Some("1000".into()),
            total_distance_unit: Some("yd".into()),
            total_energy_burned: Some("50000".into()),
            total_energy_burned_unit: Some("cal".into()),
            start_date: Some("2026-04-02 05:00:00 +0000".into()),
            end_date: Some("2026-04-02 05:10:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert!(approx_eq(w_small_cal.total_distance.unwrap(), 0.9144));
        assert_eq!(w_small_cal.total_distance_unit.as_deref(), Some("km"));
        assert!(approx_eq(w_small_cal.total_energy_burned.unwrap(), 50.0));
        assert_eq!(
            w_small_cal.total_energy_burned_unit.as_deref(),
            Some("kcal")
        );

        let w_joules = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeWalking".into()),
            total_energy_burned: Some("41840".into()),
            total_energy_burned_unit: Some("J".into()),
            start_date: Some("2026-04-02 05:00:00 +0000".into()),
            end_date: Some("2026-04-02 05:10:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert!(approx_eq(w_joules.total_energy_burned.unwrap(), 10.0));
        assert_eq!(w_joules.total_energy_burned_unit.as_deref(), Some("kcal"));

        // Unknown units preserve raw values and units unchanged.
        let w_unknown = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeRowing".into()),
            duration: Some("12".into()),
            duration_unit: Some("beats".into()),
            total_distance: Some("50".into()),
            total_distance_unit: Some("laps".into()),
            total_energy_burned: Some("77".into()),
            total_energy_burned_unit: Some("Wh".into()),
            start_date: Some("2026-04-02 05:00:00 +0000".into()),
            end_date: Some("2026-04-02 05:10:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(w_unknown.duration, Some(12.0));
        assert_eq!(w_unknown.duration_unit.as_deref(), Some("beats"));
        assert_eq!(w_unknown.total_distance, Some(50.0));
        assert_eq!(w_unknown.total_distance_unit.as_deref(), Some("laps"));
        assert_eq!(w_unknown.total_energy_burned, Some(77.0));
        assert_eq!(w_unknown.total_energy_burned_unit.as_deref(), Some("Wh"));
    }

    #[test]
    fn xml_and_csv_produce_identical_dedupe_keys_for_records_and_workouts() {
        // Numeric record: XML "92" vs CSV "92.0" (and "-0.0" vs "0")
        let xml_rec = normalize_record(RawRecord {
            record_type: Some("HKQuantityTypeIdentifierHeartRate".into()),
            value: Some("92".into()),
            unit: Some("count/min".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-03-25 08:42:57 +0000".into()),
            end_date: Some("2026-03-25 08:42:57 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        let csv_rec = normalize_record(RawRecord {
            record_type: Some("HKQuantityTypeIdentifierHeartRate".into()),
            value: Some("92.0".into()),
            unit: Some("count/min".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-03-25 08:42:57 +0000".into()),
            end_date: Some("2026-03-25 08:42:57 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(xml_rec.dedupe_key, csv_rec.dedupe_key);

        let neg_zero = normalize_record(RawRecord {
            record_type: Some("HKQuantityTypeIdentifierStepCount".into()),
            value: Some("-0.0".into()),
            unit: Some("count".into()),
            source_name: Some("iPhone".into()),
            start_date: Some("2026-03-25 08:00:00 +0000".into()),
            end_date: Some("2026-03-25 08:01:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        let pos_zero = normalize_record(RawRecord {
            record_type: Some("HKQuantityTypeIdentifierStepCount".into()),
            value: Some("0".into()),
            unit: Some("count".into()),
            source_name: Some("iPhone".into()),
            start_date: Some("2026-03-25 08:00:00 +0000".into()),
            end_date: Some("2026-03-25 08:01:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(neg_zero.dedupe_key, pos_zero.dedupe_key);
        assert_eq!(neg_zero.value_num.unwrap().to_bits(), 0.0_f64.to_bits());

        // Workout: XML 26.486 min vs CSV 1589.16 sec
        let xml_workout = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeSwimming".into()),
            duration: Some("26.486".into()),
            duration_unit: Some("min".into()),
            total_distance: Some("0.8".into()),
            total_distance_unit: Some("km".into()),
            total_energy_burned: Some("96.8736".into()),
            total_energy_burned_unit: Some("kcal".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-04-02 05:36:25 +0000".into()),
            end_date: Some("2026-04-02 06:02:54 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        let csv_workout = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeSwimming".into()),
            duration: Some("1589.16".into()),
            duration_unit: Some("sec".into()),
            total_distance: Some("800".into()),
            total_distance_unit: Some("m".into()),
            total_energy_burned: Some("96.8736".into()),
            total_energy_burned_unit: Some("kcal".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-04-02 05:36:25 +0000".into()),
            end_date: Some("2026-04-02 06:02:54 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(xml_workout.dedupe_key, csv_workout.dedupe_key);

        // Half-second boundary: XML 3-decimal minutes (26.491 min = 1589.46s) vs
        // CSV seconds (1589.51s) still produce the same dedupe_key.
        let xml_boundary = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeSwimming".into()),
            duration: Some("26.491".into()),
            duration_unit: Some("min".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-04-02 05:36:25 +0000".into()),
            end_date: Some("2026-04-02 06:02:54 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        let csv_boundary = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeSwimming".into()),
            duration: Some("1589.51".into()),
            duration_unit: Some("sec".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-04-02 05:36:25 +0000".into()),
            end_date: Some("2026-04-02 06:02:54 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(xml_boundary.dedupe_key, csv_boundary.dedupe_key);

        // Distinct fractional timestamps in the same second keep distinct dedupe_keys.
        let subsec_a = normalize_record(RawRecord {
            record_type: Some("HKQuantityTypeIdentifierHeartRate".into()),
            value: Some("92".into()),
            unit: Some("count/min".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-03-25 08:42:57.100 +0000".into()),
            end_date: Some("2026-03-25 08:42:57.100 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        let subsec_b = normalize_record(RawRecord {
            record_type: Some("HKQuantityTypeIdentifierHeartRate".into()),
            value: Some("92".into()),
            unit: Some("count/min".into()),
            source_name: Some("Apple Watch".into()),
            start_date: Some("2026-03-25 08:42:57.500 +0000".into()),
            end_date: Some("2026-03-25 08:42:57.500 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_ne!(subsec_a.dedupe_key, subsec_b.dedupe_key);
        assert_ne!(subsec_a.dedupe_key, xml_rec.dedupe_key);
    }

    #[test]
    fn aligns_csv_category_shorthands_with_xml_enums() {
        let cases = [
            (
                "HKCategoryTypeIdentifierAppleStandHour",
                "stood",
                "HKCategoryValueAppleStandHourStood",
            ),
            (
                "HKCategoryTypeIdentifierAppleStandHour",
                "idle",
                "HKCategoryValueAppleStandHourIdle",
            ),
            (
                "HKCategoryTypeIdentifierSleepAnalysis",
                "inBed",
                "HKCategoryValueSleepAnalysisInBed",
            ),
            (
                "HKCategoryTypeIdentifierSleepAnalysis",
                "awake",
                "HKCategoryValueSleepAnalysisAwake",
            ),
            (
                "HKCategoryTypeIdentifierSleepAnalysis",
                "asleep",
                "HKCategoryValueSleepAnalysisAsleepUnspecified",
            ),
            (
                "HKCategoryTypeIdentifierSleepAnalysis",
                "asleepUnspecified",
                "HKCategoryValueSleepAnalysisAsleepUnspecified",
            ),
            (
                "HKCategoryTypeIdentifierSleepAnalysis",
                "asleepCore",
                "HKCategoryValueSleepAnalysisAsleepCore",
            ),
            (
                "HKCategoryTypeIdentifierSleepAnalysis",
                "asleepDeep",
                "HKCategoryValueSleepAnalysisAsleepDeep",
            ),
            (
                "HKCategoryTypeIdentifierSleepAnalysis",
                "asleepREM",
                "HKCategoryValueSleepAnalysisAsleepREM",
            ),
            (
                "HKCategoryTypeIdentifierMindfulSession",
                "notApplicable",
                "HKCategoryValueNotApplicable",
            ),
        ];

        for (record_type, csv_val, xml_val) in cases {
            let csv_rec = normalize_record(RawRecord {
                record_type: Some(record_type.into()),
                value: Some(csv_val.into()),
                source_name: Some("Apple Watch".into()),
                start_date: Some("2026-03-25 08:00:00 +0000".into()),
                end_date: Some("2026-03-25 09:00:00 +0000".into()),
                ..Default::default()
            })
            .unwrap();
            let xml_rec = normalize_record(RawRecord {
                record_type: Some(record_type.into()),
                value: Some(xml_val.into()),
                source_name: Some("Apple Watch".into()),
                start_date: Some("2026-03-25 08:00:00 +0000".into()),
                end_date: Some("2026-03-25 09:00:00 +0000".into()),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(csv_rec.value_text.as_deref(), Some(xml_val));
            assert_eq!(csv_rec.dedupe_key, xml_rec.dedupe_key);
        }
    }

    #[test]
    fn filters_non_finite_floats_from_numeric_columns() {
        for bad in ["NaN", "nan", "inf", "-inf", "Infinity", "-Infinity"] {
            let rec = normalize_record(RawRecord {
                record_type: Some("HKQuantityTypeIdentifierHeartRate".into()),
                value: Some(bad.into()),
                start_date: Some("2026-03-25 08:00:00 +0000".into()),
                end_date: Some("2026-03-25 08:01:00 +0000".into()),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(rec.value_num, None, "value {bad} must not produce f64");

            let w = normalize_workout(RawWorkout {
                workout_type: Some("HKWorkoutActivityTypeRunning".into()),
                duration: Some(bad.into()),
                duration_unit: Some("min".into()),
                total_distance: Some(bad.into()),
                total_distance_unit: Some("km".into()),
                total_energy_burned: Some(bad.into()),
                total_energy_burned_unit: Some("kcal".into()),
                start_date: Some("2026-03-25 08:00:00 +0000".into()),
                end_date: Some("2026-03-25 08:30:00 +0000".into()),
                ..Default::default()
            })
            .unwrap();
            assert_eq!(w.duration, None);
            assert_eq!(w.total_distance, None);
            assert_eq!(w.total_energy_burned, None);
        }

        // Scaling overflow to Infinity is also filtered out.
        let overflow = normalize_workout(RawWorkout {
            workout_type: Some("HKWorkoutActivityTypeRunning".into()),
            duration: Some("1e308".into()),
            duration_unit: Some("hr".into()),
            start_date: Some("2026-03-25 08:00:00 +0000".into()),
            end_date: Some("2026-03-25 08:30:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(overflow.duration, None);
    }

    #[test]
    fn dedupe_key_separator_prevents_pipe_collision() {
        let a = normalize_record(RawRecord {
            record_type: Some("HKQuantityTypeIdentifierStepCount".into()),
            value: Some("10".into()),
            unit: Some("count".into()),
            source_name: Some("A|B".into()),
            start_date: Some("2026-03-25 08:00:00 +0000".into()),
            end_date: Some("2026-03-25 08:01:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        let b = normalize_record(RawRecord {
            record_type: Some("HKQuantityTypeIdentifierStepCount".into()),
            value: Some("10".into()),
            unit: Some("B|count".into()),
            source_name: Some("A".into()),
            start_date: Some("2026-03-25 08:00:00 +0000".into()),
            end_date: Some("2026-03-25 08:01:00 +0000".into()),
            ..Default::default()
        })
        .unwrap();
        assert_ne!(a.dedupe_key, b.dedupe_key);
    }
}
