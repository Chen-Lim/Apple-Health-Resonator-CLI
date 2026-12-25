use std::io::{BufRead, Read};

use anyhow::{Context, Result};
use csv::{ReaderBuilder, StringRecord};

use crate::parser::xml_reader::XmlEntity;

/// Streams rows from a single SimpleHealthExportCSV file and adapts them to
/// `XmlEntity` so the rest of the ingest pipeline (extractor → normalizer →
/// writer) is reused unchanged.
///
/// `type_id` is the HealthKit identifier carried by the file name, e.g.
/// `HKQuantityTypeIdentifierHeartRate` or `HKWorkoutActivityTypeSwimming`.
pub struct CsvStream<'a> {
    inner: csv::Reader<Box<dyn Read + 'a>>,
    headers: Vec<String>,
    record_buf: StringRecord,
    kind: CsvKind,
}

enum CsvKind {
    Record { type_id: String },
    Workout { activity_type: String },
}

pub fn open_csv_stream<'a, R: BufRead + 'a>(mut reader: R, type_id: &str) -> Result<CsvStream<'a>> {
    let kind = csv_kind_from_type_id(type_id);

    // SimpleHealthExportCSV prefixes every file with `sep=,` (Excel hint). Skip
    // it; otherwise treat the line as the header row. Empty files produce an
    // empty stream rather than aborting an entire multi-file CSV bundle.
    let mut first_line = String::new();
    let bytes = reader
        .read_line(&mut first_line)
        .context("failed to read first line of csv")?;
    if bytes == 0 {
        return Ok(CsvStream {
            inner: ReaderBuilder::new()
                .has_headers(true)
                .flexible(true)
                .from_reader(Box::new(std::io::empty())),
            headers: Vec::new(),
            record_buf: StringRecord::new(),
            kind,
        });
    }
    let clean_first = first_line.strip_prefix('\u{feff}').unwrap_or(&first_line);
    let trimmed = clean_first.trim_end_matches(['\r', '\n']);
    let body: Box<dyn Read + 'a> = if trimmed.eq_ignore_ascii_case("sep=,") {
        Box::new(reader)
    } else {
        let cursor = std::io::Cursor::new(clean_first.as_bytes().to_vec());
        Box::new(cursor.chain(reader))
    };

    let mut csv = ReaderBuilder::new()
        .has_headers(true)
        .flexible(true)
        .from_reader(body);

    let headers = csv
        .headers()
        .context("failed to read csv header row")?
        .iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>();

    Ok(CsvStream {
        inner: csv,
        headers,
        record_buf: StringRecord::new(),
        kind,
    })
}

fn csv_kind_from_type_id(type_id: &str) -> CsvKind {
    if let Some(activity) = type_id.strip_prefix("HKWorkoutActivityType") {
        CsvKind::Workout {
            activity_type: activity.to_string(),
        }
    } else {
        CsvKind::Record {
            type_id: type_id.to_string(),
        }
    }
}

impl CsvStream<'_> {
    pub fn next_entity(&mut self) -> Result<Option<XmlEntity>> {
        let has = self
            .inner
            .read_record(&mut self.record_buf)
            .context("failed to read csv row")?;
        if !has {
            return Ok(None);
        }
        Ok(Some(match &self.kind {
            CsvKind::Record { type_id } => {
                XmlEntity::Record(record_attrs(type_id, &self.headers, &self.record_buf))
            }
            CsvKind::Workout { activity_type } => XmlEntity::Workout(workout_attrs(
                activity_type,
                &self.headers,
                &self.record_buf,
            )),
        }))
    }
}

fn record_attrs(type_id: &str, headers: &[String], row: &StringRecord) -> Vec<(String, String)> {
    let mut attrs = Vec::with_capacity(headers.len() + 1);
    attrs.push(("type".to_string(), type_id.to_string()));
    for (idx, header) in headers.iter().enumerate() {
        let Some(raw) = row.get(idx) else { continue };
        let value = raw.trim();
        if value.is_empty() {
            continue;
        }
        match header.as_str() {
            "type" => continue, // file name is authoritative
            "value" | "unit" | "sourceName" | "sourceVersion" | "device" | "creationDate"
            | "startDate" | "endDate" => {
                attrs.push((header.clone(), value.to_string()));
            }
            _ => {}
        }
    }
    attrs
}

fn workout_attrs(
    activity_type: &str,
    headers: &[String],
    row: &StringRecord,
) -> Vec<(String, String)> {
    let mut attrs = Vec::with_capacity(headers.len() + 3);
    attrs.push((
        "workoutActivityType".to_string(),
        format!("HKWorkoutActivityType{activity_type}"),
    ));
    for (idx, header) in headers.iter().enumerate() {
        let Some(raw) = row.get(idx) else { continue };
        let value = raw.trim();
        if value.is_empty() {
            continue;
        }
        match header.as_str() {
            "duration"
            | "durationUnit"
            | "totalDistanceUnit"
            | "totalEnergyBurnedUnit"
            | "sourceName"
            | "creationDate"
            | "startDate"
            | "endDate" => {
                attrs.push((header.clone(), value.to_string()));
            }
            // CSV embeds units inside the value (e.g. "96.8736 kcal", "800 m");
            // split numeric part and unit so normalizer can convert units accurately.
            "totalEnergyBurned" => {
                push_value_and_unit(
                    &mut attrs,
                    "totalEnergyBurned",
                    "totalEnergyBurnedUnit",
                    value,
                );
            }
            "totalDistance" => {
                push_value_and_unit(&mut attrs, "totalDistance", "totalDistanceUnit", value);
            }
            _ => {}
        }
    }
    attrs
}

fn push_value_and_unit(
    attrs: &mut Vec<(String, String)>,
    value_key: &str,
    unit_key: &str,
    raw: &str,
) {
    let (numeric, unit) = split_value_and_unit(raw);
    if !numeric.is_empty() {
        attrs.push((value_key.to_string(), numeric.to_string()));
    }
    if let Some(u) = unit {
        attrs.push((unit_key.to_string(), u.to_string()));
    }
}

fn split_value_and_unit(raw: &str) -> (&str, Option<&str>) {
    let trimmed = raw.trim();
    match trimmed.split_once(char::is_whitespace) {
        Some((numeric, rest)) => {
            let unit = rest.trim();
            (numeric, (!unit.is_empty()).then_some(unit))
        }
        None => (trimmed, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor};

    fn open<'a>(bytes: &'a [u8], type_id: &str) -> CsvStream<'a> {
        open_csv_stream(BufReader::new(Cursor::new(bytes)), type_id).unwrap()
    }

    #[test]
    fn parses_quantity_record() {
        let csv = b"sep=,\ntype,sourceName,sourceVersion,productType,device,startDate,endDate,unit,value\nHKQuantityTypeIdentifierHeartRate,Watch,26.3,Watch7,dev,2026-03-25 08:42:57 +0000,2026-03-25 08:42:57 +0000,count/min,92.0\n";
        let mut s = open(csv, "HKQuantityTypeIdentifierHeartRate");
        let e = s.next_entity().unwrap().expect("row");
        match e {
            XmlEntity::Record(attrs) => {
                let m: std::collections::HashMap<_, _> = attrs.into_iter().collect();
                assert_eq!(m.get("type").unwrap(), "HKQuantityTypeIdentifierHeartRate");
                assert_eq!(m.get("value").unwrap(), "92.0");
                assert_eq!(m.get("unit").unwrap(), "count/min");
                assert_eq!(m.get("startDate").unwrap(), "2026-03-25 08:42:57 +0000");
            }
            _ => panic!("expected record"),
        }
        assert!(s.next_entity().unwrap().is_none());
    }

    #[test]
    fn parses_workout_with_units_in_values() {
        let csv = b"sep=,\ntype,sourceName,sourceVersion,productType,device,startDate,endDate,activityType,duration,durationUnit,totalEnergyBurned,totalDistance\nHKWorkoutTypeIdentifier,Watch,26.4,Watch7,dev,2026-04-02 05:36:25 +0000,2026-04-02 06:02:54 +0000,Swimming,1589.16,sec,96.8736 kcal,800 m\n";
        let mut s = open(csv, "HKWorkoutActivityTypeSwimming");
        let e = s.next_entity().unwrap().expect("row");
        match e {
            XmlEntity::Workout(attrs) => {
                let m: std::collections::HashMap<_, _> = attrs.into_iter().collect();
                assert_eq!(
                    m.get("workoutActivityType").unwrap(),
                    "HKWorkoutActivityTypeSwimming"
                );
                assert_eq!(m.get("duration").unwrap(), "1589.16");
                assert_eq!(m.get("durationUnit").unwrap(), "sec");
                assert_eq!(m.get("totalEnergyBurned").unwrap(), "96.8736");
                assert_eq!(m.get("totalEnergyBurnedUnit").unwrap(), "kcal");
                assert_eq!(m.get("totalDistance").unwrap(), "800");
                assert_eq!(m.get("totalDistanceUnit").unwrap(), "m");
            }
            _ => panic!("expected workout"),
        }
    }

    #[test]
    fn streams_non_static_borrowed_reader_without_buffering_whole_entry() {
        let owned = String::from(
            "sep=,\ntype,sourceName,startDate,endDate,duration,durationUnit,totalEnergyBurned,totalDistance\n\
             HKWorkoutTypeIdentifier,Watch,2026-04-02 05:36:25 +0000,2026-04-02 06:02:54 +0000,1589.16,sec,405.3 kJ,5.5\n",
        );
        let borrowed: &[u8] = owned.as_bytes();
        let mut stream =
            open_csv_stream(BufReader::new(borrowed), "HKWorkoutActivityTypeRunning").unwrap();
        let e = stream.next_entity().unwrap().expect("row");
        match e {
            XmlEntity::Workout(attrs) => {
                let m: std::collections::HashMap<_, _> = attrs.into_iter().collect();
                assert_eq!(m.get("totalEnergyBurned").unwrap(), "405.3");
                assert_eq!(m.get("totalEnergyBurnedUnit").unwrap(), "kJ");
                assert_eq!(m.get("totalDistance").unwrap(), "5.5");
                assert!(!m.contains_key("totalDistanceUnit"));
            }
            _ => panic!("expected workout"),
        }
    }

    #[test]
    fn parses_category_value_text() {
        let csv = b"sep=,\ntype,sourceName,sourceVersion,productType,device,startDate,endDate,value\nHKCategoryTypeIdentifierAppleStandHour,Watch,26.3,Watch7,dev,2026-03-25 08:00:00 +0000,2026-03-25 09:00:00 +0000,stood\n";
        let mut s = open(csv, "HKCategoryTypeIdentifierAppleStandHour");
        let e = s.next_entity().unwrap().expect("row");
        match e {
            XmlEntity::Record(attrs) => {
                let m: std::collections::HashMap<_, _> = attrs.into_iter().collect();
                assert_eq!(m.get("value").unwrap(), "stood");
            }
            _ => panic!(),
        }
    }

    #[test]
    fn tolerates_empty_sep_only_header_only_and_bom_csvs() {
        for empty_case in [
            &b""[..],
            b"sep=,\n",
            b"sep=,\r\n",
            b"\xef\xbb\xbfsep=,\n",
            b"sep=,\ntype,sourceName,startDate,endDate,value\n",
            b"type,sourceName,startDate,endDate,value\n",
        ] {
            let mut s = open(empty_case, "HKQuantityTypeIdentifierHeartRate");
            assert!(s.next_entity().unwrap().is_none());
        }

        // BOM before header without sep=, still parses cleanly.
        let bom_csv = b"\xef\xbb\xbftype,sourceName,startDate,endDate,value\nHKQuantityTypeIdentifierHeartRate,Watch,2026-03-25 08:00:00 +0000,2026-03-25 08:00:00 +0000,72\n";
        let mut s = open(bom_csv, "HKQuantityTypeIdentifierHeartRate");
        let e = s.next_entity().unwrap().expect("row");
        match e {
            XmlEntity::Record(attrs) => {
                let m: std::collections::HashMap<_, _> = attrs.into_iter().collect();
                assert_eq!(m.get("value").unwrap(), "72");
                assert_eq!(m.get("sourceName").unwrap(), "Watch");
            }
            _ => panic!("expected record"),
        }
    }
}
