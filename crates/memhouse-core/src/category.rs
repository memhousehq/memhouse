// SPDX-License-Identifier: Apache-2.0
//! What an extracted fact is about, from a closed list (G26).
//!
//! "Which cities has John been to?" shares no word with "John flew to Seattle". With
//! `[enrich] categories` the extractor gives each fact up to [`MAX_PER_FACT`] categories, kept as
//! tags (`about:place`), and with `[memory] category_weight` a recall whose question names a
//! category ([`crate::query::categories`]) runs one more probe over the facts with its tag. The
//! list is closed: a word the model made up is dropped, so nothing said in a session becomes a tag.

/// The categories and what the extractor is told about each.
pub const CATEGORIES: [(&str, &str); 20] = [
    ("place", "a city, country or other place someone visited, lives in or wants to go to"),
    ("book", "a book, author or something read"),
    ("film", "a film, series or show"),
    ("music", "a song, band, concert or instrument"),
    ("food", "a dish, recipe, drink or restaurant"),
    ("pet", "a pet or another animal"),
    ("sport", "a sport, workout or race"),
    ("hobby", "something done for fun"),
    ("game", "a video, board or card game, or a tournament"),
    ("job", "a job, employer, business or career"),
    ("study", "a course, class, school or degree"),
    ("health", "an illness, injury, treatment or diet"),
    ("event", "a party, festival, wedding, conference or another event"),
    ("item", "something bought, owned, made or given"),
    ("vehicle", "a car, bicycle or another vehicle"),
    ("person", "a relative, friend, colleague or another person"),
    ("goal", "a goal, plan or dream"),
    ("art", "a painting, photo, craft or another work of art"),
    ("community", "volunteering, a charity, a cause or a group"),
    ("outdoors", "a hike, a camping trip, a park, a beach"),
];

/// Categories kept per fact: with more, a tag stops telling facts apart.
pub const MAX_PER_FACT: usize = 3;

pub fn is_known(name: &str) -> bool {
    CATEGORIES.iter().any(|(n, _)| *n == name)
}

/// The tag a fact of this category carries.
pub fn tag(name: &str) -> String {
    format!("about:{name}")
}

/// The tags of the categories a model named: those of the list, each once, at most
/// [`MAX_PER_FACT`]. Anything else in the answer is dropped.
pub(crate) fn tags(named: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    let one = named.as_str().map(|s| vec![s]);
    for name in one.unwrap_or_else(|| named.as_array().map_or(vec![], |l| l.iter().filter_map(|v| v.as_str()).collect())) {
        let name = name.trim().to_lowercase();
        let t = tag(&name);
        if is_known(&name) && !out.contains(&t) && out.len() < MAX_PER_FACT {
            out.push(t);
        }
    }
    out
}

/// What the extraction prompt gains when facts get categories.
pub(crate) fn instructions() -> String {
    let list: Vec<String> = CATEGORIES.iter().map(|(n, what)| format!("- {n}: {what}")).collect();
    format!(
        "\n\nEach fact also has \"categories\": what it is about, one to {MAX_PER_FACT} names from this list, in English and exactly as written here, or [] when none fits. A trip to Rome is [\"place\"], a dog's birthday party [\"pet\", \"event\"].\n{}\nExample: {{\"text\": \"...\", \"kind\": \"event\", \"when\": null, \"date\": null, \"categories\": [\"place\"], \"rounds\": [1]}}",
        list.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_names_of_the_list_become_tags() {
        assert_eq!(tags(&json!(["Place", "place", " event", "Rosa's secret", 7])), ["about:place", "about:event"]);
        assert_eq!(tags(&json!("pet")), ["about:pet"]);
        assert_eq!(tags(&json!(["place", "book", "film", "music"])).len(), MAX_PER_FACT);
        assert!(tags(&json!(null)).is_empty() && tags(&json!({ "place": true })).is_empty());
    }

    #[test]
    fn the_extractor_is_told_every_category() {
        assert!(CATEGORIES.iter().all(|(n, _)| instructions().contains(&format!("\n- {n}: "))));
    }
}
