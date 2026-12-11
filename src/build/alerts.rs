//! Alert entities.
//!
//! Invariant: each distinct tracker alert, compared by its header, description, and url in both
//! languages, is published once, informing every matched trip instance that carries it, and
//! only matched trips are informed. An alert that no matched train carries is not published.
//! Alerts are numbered in order of first appearance, so the output depends only on the input.

use super::Run;
use crate::gtfs_rt::translated_string::Translation;
use crate::gtfs_rt::{Alert, EntitySelector, FeedEntity, TranslatedString, TripDescriptor};
use crate::tracker::{Localized, TrackerAlert, Train};

/// The alerts of one fresh train, and its trip instance if it was matched.
#[derive(Debug)]
pub(super) struct Source<'a> {
    alerts: &'a [TrackerAlert],
    trip: Option<TripDescriptor>,
}

impl<'a> Source<'a> {
    /// A train that was not matched: its alerts count for ordering but inform no trip.
    pub(super) fn unmatched(train: &'a Train) -> Self {
        Self {
            alerts: &train.alerts,
            trip: None,
        }
    }

    /// A matched train, informing its trip instance.
    pub(super) fn matched(run: &Run<'a>) -> Self {
        Self {
            alerts: &run.train.alerts,
            trip: Some(run.trip_descriptor()),
        }
    }
}

/// One Alert entity per distinct alert that a matched train carries, with ids `alert-1`,
/// `alert-2`, ... in order of first appearance in `sources`.
pub(super) fn entities(sources: &[Source<'_>]) -> Vec<FeedEntity> {
    // Distinct alerts in order of first appearance, each with the trips it informs. A train
    // carries a handful of alerts at most, so a linear search is enough.
    let mut distinct: Vec<(&TrackerAlert, Vec<&TripDescriptor>)> = Vec::new();
    for source in sources {
        for alert in source.alerts {
            if !distinct.iter().any(|(seen, _)| *seen == alert) {
                distinct.push((alert, Vec::new()));
            }
            if let Some(trip) = &source.trip
                && let Some((_, trips)) = distinct.iter_mut().find(|(seen, _)| *seen == alert)
                && !trips.contains(&trip)
            {
                trips.push(trip);
            }
        }
    }
    distinct
        .into_iter()
        .filter(|(_, trips)| !trips.is_empty())
        .enumerate()
        .map(|(index, (alert, trips))| FeedEntity {
            id: format!("alert-{}", index + 1),
            alert: Some(Alert {
                informed_entity: trips
                    .into_iter()
                    .map(|trip| EntitySelector {
                        trip: Some(trip.clone()),
                        ..EntitySelector::default()
                    })
                    .collect(),
                url: translated(&alert.url),
                header_text: translated(&alert.header),
                description_text: translated(&alert.description),
                ..Alert::default()
            }),
            ..FeedEntity::default()
        })
        .collect()
}

/// The `en` and `fr` texts as translations, leaving out an empty one; `None` if both are empty.
fn translated(text: &Localized) -> Option<TranslatedString> {
    let translation: Vec<Translation> = [("en", &text.en), ("fr", &text.fr)]
        .into_iter()
        .filter(|(_, text)| !text.is_empty())
        .map(|(language, text)| Translation {
            text: text.clone(),
            language: Some(language.to_owned()),
        })
        .collect();
    (!translation.is_empty()).then_some(TranslatedString { translation })
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{alert, localized, run, train, trip, ts};
    use super::*;
    use crate::gtfs_rt::translated_string::Translation;
    use crate::gtfs_rt::{Alert, TranslatedString};
    use crate::static_feed::Trip;

    fn translation(text: &str, language: &str) -> Translation {
        Translation {
            text: text.to_owned(),
            language: Some(language.to_owned()),
        }
    }

    fn alerts(entities: &[FeedEntity]) -> Vec<(&str, &Alert)> {
        entities
            .iter()
            .map(|e| (e.id.as_str(), e.alert.as_ref().unwrap()))
            .collect()
    }

    fn trip_with_id(id: &str) -> Trip {
        Trip {
            trip_id: id.to_owned(),
            ..trip()
        }
    }

    fn informed_trip_ids(alert: &Alert) -> Vec<&str> {
        alert
            .informed_entity
            .iter()
            .map(|e| e.trip.as_ref().unwrap().trip_id.as_deref().unwrap())
            .collect()
    }

    #[test]
    fn alerts_deduplicated_across_trains() {
        let (trip_a, trip_b) = (trip_with_id("TA"), trip_with_id("TB"));
        let mut first = train("1", Vec::new());
        first.alerts = vec![alert("General advisory")];
        let mut second = train("2", Vec::new());
        second.alerts = vec![alert("General advisory")];
        let runs = [
            run(&first, &trip_a, ts("2026-11-24T15:00:00Z")),
            run(&second, &trip_b, ts("2026-11-24T15:00:00Z")),
        ];
        let sources: Vec<_> = runs.iter().map(Source::matched).collect();
        let entities = entities(&sources);
        let alerts = alerts(&entities);
        assert_eq!(alerts.len(), 1);
        let (id, alert) = alerts[0];
        assert_eq!(id, "alert-1");
        assert_eq!(informed_trip_ids(alert), ["TA", "TB"]);
        let informed = alert.informed_entity[1].trip.as_ref().unwrap();
        assert_eq!(informed.route_id.as_deref(), Some("R1"));
        assert_eq!(informed.start_date.as_deref(), Some("20261124"));
    }

    #[test]
    fn alerts_differing_in_one_field_are_distinct() {
        let trip = trip();
        let mut other_url = alert("Delay");
        other_url.url.fr = "https://example.com/autre".to_owned();
        let mut t = train("1", Vec::new());
        t.alerts = vec![alert("Delay"), other_url, alert("Delay")];
        let runs = [run(&t, &trip, ts("2026-11-24T15:00:00Z"))];
        let sources: Vec<_> = runs.iter().map(Source::matched).collect();
        let entities = entities(&sources);
        let alerts = alerts(&entities);
        let ids: Vec<_> = alerts.iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, ["alert-1", "alert-2"]);
        // The repeat on the same train informs the trip once.
        assert_eq!(informed_trip_ids(alerts[0].1), ["T1"]);
    }

    #[test]
    fn alert_has_en_and_fr() {
        let trip = trip();
        let mut t = train("1", Vec::new());
        t.alerts = vec![alert("Delay")];
        let runs = [run(&t, &trip, ts("2026-11-24T15:00:00Z"))];
        let sources: Vec<_> = runs.iter().map(Source::matched).collect();
        let entities = entities(&sources);
        let (_, alert) = alerts(&entities)[0];
        assert_eq!(
            alert.header_text,
            Some(TranslatedString {
                translation: vec![translation("Delay", "en"), translation("Delay (fr)", "fr")],
            })
        );
        assert_eq!(
            alert.description_text,
            Some(TranslatedString {
                translation: vec![translation("Details", "en"), translation("Détails", "fr")],
            })
        );
        assert_eq!(
            alert.url,
            Some(TranslatedString {
                translation: vec![
                    translation("https://example.com/en", "en"),
                    translation("https://example.com/fr", "fr"),
                ],
            })
        );
    }

    #[test]
    fn empty_translations_and_url_are_omitted() {
        let trip = trip();
        let mut t = train("1", Vec::new());
        t.alerts = vec![TrackerAlert {
            header: localized("English only", ""),
            description: localized("", "Français seulement"),
            url: localized("", ""),
        }];
        let runs = [run(&t, &trip, ts("2026-11-24T15:00:00Z"))];
        let sources: Vec<_> = runs.iter().map(Source::matched).collect();
        let entities = entities(&sources);
        let (_, alert) = alerts(&entities)[0];
        assert_eq!(
            alert.header_text.as_ref().unwrap().translation,
            [translation("English only", "en")]
        );
        assert_eq!(
            alert.description_text.as_ref().unwrap().translation,
            [translation("Français seulement", "fr")]
        );
        assert_eq!(alert.url, None);
    }

    #[test]
    fn alert_only_on_unmatched_trains_is_dropped() {
        let trip = trip();
        let mut unmatched = train("97", Vec::new());
        unmatched.alerts = vec![alert("Niagara"), alert("Shared")];
        let mut matched = train("1", Vec::new());
        matched.alerts = vec![alert("Local"), alert("Shared")];
        let runs = [run(&matched, &trip, ts("2026-11-24T15:00:00Z"))];
        let sources = vec![Source::unmatched(&unmatched), Source::matched(&runs[0])];
        let entities = entities(&sources);
        let headers: Vec<_> = alerts(&entities)
            .into_iter()
            .map(|(id, a)| {
                (
                    id,
                    a.header_text.as_ref().unwrap().translation[0].text.as_str(),
                )
            })
            .collect();
        // "Shared" first appeared on the unmatched train, so it comes first; numbering has no
        // gap for the dropped "Niagara".
        assert_eq!(headers, [("alert-1", "Shared"), ("alert-2", "Local")]);
        assert_eq!(informed_trip_ids(alerts(&entities)[0].1), ["T1"]);
    }

    #[test]
    fn no_alerts_no_entities() {
        let t = train("1", Vec::new());
        assert!(entities(&[Source::unmatched(&t)]).is_empty());
        assert!(entities(&[]).is_empty());
    }
}
