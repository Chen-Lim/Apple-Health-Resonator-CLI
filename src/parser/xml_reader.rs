use std::io::BufRead;

use anyhow::Result;
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;

pub enum XmlEntity {
    Record(Vec<(String, String)>),
    Workout(Vec<(String, String)>),
}

pub struct XmlStream<R: BufRead> {
    reader: Reader<R>,
    buf: Vec<u8>,
}

impl<R: BufRead> XmlStream<R> {
    pub fn new(source: R) -> Self {
        let mut xml_reader = Reader::from_reader(source);
        xml_reader.config_mut().trim_text(true);
        Self {
            reader: xml_reader,
            buf: Vec::with_capacity(8 * 1024),
        }
    }

    pub fn next_entity(&mut self) -> Result<Option<XmlEntity>> {
        loop {
            self.buf.clear();
            match self.reader.read_event_into(&mut self.buf)? {
                Event::Start(ref start) if start.name().as_ref() == b"Record" => {
                    return Ok(Some(XmlEntity::Record(attributes(start, &self.reader)?)));
                }
                Event::Empty(ref start) if start.name().as_ref() == b"Record" => {
                    return Ok(Some(XmlEntity::Record(attributes(start, &self.reader)?)));
                }
                Event::Start(ref start) if start.name().as_ref() == b"Workout" => {
                    let mut attrs = attributes(start, &self.reader)?;
                    self.backfill_workout_statistics(&mut attrs)?;
                    return Ok(Some(XmlEntity::Workout(attrs)));
                }
                Event::Empty(ref start) if start.name().as_ref() == b"Workout" => {
                    return Ok(Some(XmlEntity::Workout(attributes(start, &self.reader)?)));
                }
                Event::Eof => return Ok(None),
                _ => {}
            }
        }
    }

    fn backfill_workout_statistics(&mut self, attrs: &mut Vec<(String, String)>) -> Result<()> {
        let mut has_energy = has_non_empty_attr(attrs, "totalEnergyBurned");
        let mut has_distance = has_non_empty_attr(attrs, "totalDistance");

        let mut child_buf = Vec::with_capacity(4 * 1024);
        let mut depth = 1usize;

        while depth > 0 {
            child_buf.clear();
            match self.reader.read_event_into(&mut child_buf)? {
                Event::Start(ref start) => {
                    if depth == 1 && start.name().as_ref() == b"WorkoutStatistics" {
                        apply_workout_statistics(
                            start,
                            &self.reader,
                            attrs,
                            &mut has_energy,
                            &mut has_distance,
                        )?;
                    }
                    depth += 1;
                }
                Event::Empty(ref start)
                    if depth == 1 && start.name().as_ref() == b"WorkoutStatistics" =>
                {
                    apply_workout_statistics(
                        start,
                        &self.reader,
                        attrs,
                        &mut has_energy,
                        &mut has_distance,
                    )?;
                }
                Event::End(_) => {
                    depth -= 1;
                }
                Event::Eof => break,
                _ => {}
            }
        }

        Ok(())
    }

    #[cfg(test)]
    fn buf_capacity(&self) -> usize {
        self.buf.capacity()
    }
}

fn has_non_empty_attr(attrs: &[(String, String)], key: &str) -> bool {
    attrs.iter().any(|(k, v)| k == key && !v.trim().is_empty())
}

fn apply_workout_statistics<R: BufRead>(
    start: &BytesStart<'_>,
    reader: &Reader<R>,
    workout_attrs: &mut Vec<(String, String)>,
    has_energy: &mut bool,
    has_distance: &mut bool,
) -> Result<()> {
    if *has_energy && *has_distance {
        return Ok(());
    }

    let stat_attrs = attributes(start, reader)?;
    let stat_type = stat_attrs
        .iter()
        .find(|(k, _)| k == "type")
        .map(|(_, v)| v.trim());
    let sum = stat_attrs
        .iter()
        .find(|(k, _)| k == "sum")
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty());
    let unit = stat_attrs
        .iter()
        .find(|(k, _)| k == "unit")
        .map(|(_, v)| v.trim())
        .filter(|v| !v.is_empty());

    let (Some(stat_type), Some(sum)) = (stat_type, sum) else {
        return Ok(());
    };

    if !*has_energy && stat_type == "HKQuantityTypeIdentifierActiveEnergyBurned" {
        workout_attrs.push(("totalEnergyBurned".to_string(), sum.to_string()));
        if let Some(u) = unit {
            workout_attrs.push(("totalEnergyBurnedUnit".to_string(), u.to_string()));
        }
        *has_energy = true;
    } else if !*has_distance && stat_type.starts_with("HKQuantityTypeIdentifierDistance") {
        workout_attrs.push(("totalDistance".to_string(), sum.to_string()));
        if let Some(u) = unit {
            workout_attrs.push(("totalDistanceUnit".to_string(), u.to_string()));
        }
        *has_distance = true;
    }

    Ok(())
}

fn attributes<R: BufRead>(
    start: &BytesStart<'_>,
    reader: &Reader<R>,
) -> Result<Vec<(String, String)>> {
    let mut attrs = Vec::new();
    for attr in start.attributes().with_checks(false) {
        let attr = attr?;
        let key = std::str::from_utf8(attr.key.as_ref())?.to_string();
        let value = attr
            .decode_and_unescape_value(reader.decoder())?
            .into_owned();
        attrs.push((key, value));
    }
    Ok(attrs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::extractor::{extract, ExtractedRaw};
    use std::collections::HashMap;
    use std::io::Cursor;

    #[test]
    fn buffer_capacity_stays_bounded_across_many_self_closing_records() {
        let mut xml = String::from("<HealthData>");
        for i in 0..2_000 {
            xml.push_str(&format!(
                r#"<Record type="HKQuantityTypeIdentifierStepCount" sourceName="iPhone" value="{i}" unit="count" startDate="2024-03-01 08:00:00 +0000" endDate="2024-03-01 08:01:00 +0000"/>"#
            ));
        }
        xml.push_str("</HealthData>");

        let mut stream = XmlStream::new(Cursor::new(xml.into_bytes()));
        let mut count = 0usize;
        while let Some(entity) = stream.next_entity().unwrap() {
            assert!(matches!(entity, XmlEntity::Record(_)));
            count += 1;
        }
        assert_eq!(count, 2_000);
        assert!(
            stream.buf_capacity() <= 16 * 1024,
            "XML buffer grew unexpectedly to {} bytes",
            stream.buf_capacity()
        );
    }

    #[test]
    fn parses_legacy_self_closing_workout_with_units() {
        let xml = r#"
            <HealthData>
              <Workout workoutActivityType="HKWorkoutActivityTypeRunning"
                       duration="30.5" durationUnit="min"
                       totalDistance="5.2" totalDistanceUnit="km"
                       totalEnergyBurned="320.4" totalEnergyBurnedUnit="kcal"
                       sourceName="Apple Watch"
                       startDate="2024-03-01 07:00:00 +0000"
                       endDate="2024-03-01 07:30:30 +0000"/>
            </HealthData>
        "#;
        let mut stream = XmlStream::new(Cursor::new(xml.as_bytes()));
        let entity = stream.next_entity().unwrap().expect("workout");
        match extract(entity) {
            ExtractedRaw::Workout(w) => {
                assert_eq!(
                    w.workout_type.as_deref(),
                    Some("HKWorkoutActivityTypeRunning")
                );
                assert_eq!(w.duration.as_deref(), Some("30.5"));
                assert_eq!(w.duration_unit.as_deref(), Some("min"));
                assert_eq!(w.total_distance.as_deref(), Some("5.2"));
                assert_eq!(w.total_distance_unit.as_deref(), Some("km"));
                assert_eq!(w.total_energy_burned.as_deref(), Some("320.4"));
                assert_eq!(w.total_energy_burned_unit.as_deref(), Some("kcal"));
            }
            _ => panic!("expected workout"),
        }
        assert!(stream.next_entity().unwrap().is_none());
    }

    #[test]
    fn backfills_ios16_workout_statistics_and_respects_top_level_precedence() {
        let xml = r#"
            <HealthData>
              <Workout workoutActivityType="HKWorkoutActivityTypeSwimming"
                       duration="26.486" durationUnit="min"
                       sourceName="Apple Watch"
                       startDate="2026-04-02 05:36:25 +0000"
                       endDate="2026-04-02 06:02:54 +0000">
                <MetadataEntry key="HKIndoorWorkout" value="1"/>
                <WorkoutActivity uuid="seg-1">
                  <WorkoutStatistics type="HKQuantityTypeIdentifierDistanceSwimming" sum="100" unit="m"/>
                  <WorkoutStatistics type="HKQuantityTypeIdentifierActiveEnergyBurned" sum="12" unit="kcal"/>
                </WorkoutActivity>
                <WorkoutStatistics type="HKQuantityTypeIdentifierActiveEnergyBurned" sum="96.8736" unit="kcal"/>
                <WorkoutStatistics type="HKQuantityTypeIdentifierDistanceSwimming" sum="800" unit="m"/>
                <WorkoutStatistics type="HKQuantityTypeIdentifierHeartRate" average="145" unit="count/min"/>
              </Workout>
              <Workout workoutActivityType="HKWorkoutActivityTypeCycling"
                       duration="45" durationUnit="min"
                       totalDistance="15.0" totalDistanceUnit="km"
                       totalEnergyBurned="400" totalEnergyBurnedUnit="kcal"
                       sourceName="Apple Watch"
                       startDate="2026-04-03 05:00:00 +0000"
                       endDate="2026-04-03 05:45:00 +0000">
                <WorkoutStatistics type="HKQuantityTypeIdentifierDistanceCycling" sum="999" unit="mi"/>
                <WorkoutStatistics type="HKQuantityTypeIdentifierActiveEnergyBurned" sum="999" unit="kJ"/>
              </Workout>
            </HealthData>
        "#;
        let mut stream = XmlStream::new(Cursor::new(xml.as_bytes()));

        // First workout: backfilled from direct WorkoutStatistics (ignoring nested WorkoutActivity stats).
        let first = stream.next_entity().unwrap().expect("first workout");
        let first_map: HashMap<_, _> = match first {
            XmlEntity::Workout(attrs) => attrs.into_iter().collect(),
            _ => panic!("expected workout"),
        };
        assert_eq!(first_map.get("totalEnergyBurned").unwrap(), "96.8736");
        assert_eq!(first_map.get("totalEnergyBurnedUnit").unwrap(), "kcal");
        assert_eq!(first_map.get("totalDistance").unwrap(), "800");
        assert_eq!(first_map.get("totalDistanceUnit").unwrap(), "m");

        // Second workout: top-level attributes take precedence over WorkoutStatistics.
        let second = stream.next_entity().unwrap().expect("second workout");
        match extract(second) {
            ExtractedRaw::Workout(w) => {
                assert_eq!(w.total_distance.as_deref(), Some("15.0"));
                assert_eq!(w.total_distance_unit.as_deref(), Some("km"));
                assert_eq!(w.total_energy_burned.as_deref(), Some("400"));
                assert_eq!(w.total_energy_burned_unit.as_deref(), Some("kcal"));
            }
            _ => panic!("expected workout"),
        }

        assert!(stream.next_entity().unwrap().is_none());
    }
}
