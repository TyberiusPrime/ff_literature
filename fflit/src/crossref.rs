use crate::http;
use crate::metadata::{strip_tags, Author, WorkMetadata};
use anyhow::Context;

pub fn fetch(doi_str: &str) -> anyhow::Result<WorkMetadata> {
    let url = format!("https://api.crossref.org/works/{}", doi_str);
    let response: serde_json::Value = http::client()
        .get(&url)
        .send()
        .with_context(|| format!("HTTP request failed for DOI {doi_str}"))?
        .error_for_status()
        .with_context(|| format!("CrossRef returned error for DOI {doi_str}"))?
        .json()
        .context("failed to parse CrossRef JSON")?;

    let msg = &response["message"];
    if let Some(what) = not_a_paper(msg["type"].as_str().unwrap_or("")) {
        return Err(NotAPaper { doi: doi_str.to_string(), what }.into());
    }
    Ok(parse_work(msg))
}

/// A DOI that resolves fine but names something a pdf is not: the journal it
/// appeared in, an issue of it, or a figure or table inside it. Publishers
/// print these on the page and in the metadata often enough that a pdf picks
/// one up, and filed as a paper it becomes an untitled, authorless entry.
#[derive(Debug)]
pub struct NotAPaper {
    pub doi: String,
    pub what: &'static str,
}

impl std::fmt::Display for NotAPaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} is {}, not a paper", self.doi, self.what)
    }
}

impl std::error::Error for NotAPaper {}

fn not_a_paper(crossref_type: &str) -> Option<&'static str> {
    match crossref_type {
        "journal" => Some("a journal"),
        "journal-volume" => Some("a journal volume"),
        "journal-issue" => Some("a journal issue"),
        "component" => Some("a part of a paper (figure, table, abstract)"),
        "proceedings" | "proceedings-series" | "book-series" => Some("a series"),
        _ => None,
    }
}

/// Free text bibliographic search: how a pdf that never states its DOI can
/// still be identified. Best matches first, as CrossRef ranks them.
pub fn search(query: &str, rows: usize) -> anyhow::Result<Vec<WorkMetadata>> {
    let response: serde_json::Value = http::client()
        .get("https://api.crossref.org/works")
        .query(&[
            ("query.bibliographic", query),
            ("rows", &rows.to_string()),
        ])
        .send()
        .context("HTTP request failed for CrossRef search")?
        .error_for_status()
        .context("CrossRef returned an error for the search")?
        .json()
        .context("failed to parse CrossRef JSON")?;

    Ok(response["message"]["items"]
        .as_array()
        .map(|items| items.iter().map(parse_work).collect())
        .unwrap_or_default())
}

/// Look a book up by ISBN. Returns `None` when CrossRef knows the ISBN only
/// through the chapters of an edited volume: a chapter record would describe
/// the wrong thing for a whole-book pdf.
pub fn fetch_isbn(isbn13: &str) -> anyhow::Result<Option<WorkMetadata>> {
    let response: serde_json::Value = http::client()
        .get("https://api.crossref.org/works")
        .query(&[
            ("filter", format!("isbn:{isbn13}").as_str()),
            ("rows", "20"),
        ])
        .send()
        .with_context(|| format!("HTTP request failed for ISBN {isbn13}"))?
        .error_for_status()
        .with_context(|| format!("CrossRef returned an error for ISBN {isbn13}"))?
        .json()
        .context("failed to parse CrossRef JSON")?;

    let Some(items) = response["message"]["items"].as_array() else {
        return Ok(None);
    };
    Ok(items
        .iter()
        .find(|it| is_whole_book(it["type"].as_str().unwrap_or("")))
        .map(parse_work))
}

fn is_whole_book(t: &str) -> bool {
    matches!(t, "book" | "monograph" | "edited-book" | "reference-book" | "book-set")
}

fn parse_work(msg: &serde_json::Value) -> WorkMetadata {
    let title = msg["title"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Title")
        .to_string();

    let authors = msg["author"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|a| Author {
                    family: a["family"].as_str().map(str::to_string),
                    given: a["given"].as_str().map(str::to_string),
                })
                .collect()
        })
        .unwrap_or_default();

    let year = msg["issued"]["date-parts"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|p| p.as_array())
        .and_then(|p| p.first())
        .and_then(|y| y.as_u64())
        .map(|y| y as u32);

    let entry_type = map_type(msg["type"].as_str().unwrap_or("misc")).to_string();

    let container_title = msg["container-title"]
        .as_array()
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let volume = msg["volume"].as_str().map(str::to_string);
    let issue = msg["issue"].as_str().map(str::to_string);
    let pages = msg["page"].as_str().map(str::to_string);
    let publisher = msg["publisher"].as_str().map(str::to_string);
    let abstract_text = msg["abstract"]
        .as_str()
        .map(strip_tags);

    WorkMetadata {
        doi: msg["DOI"].as_str().unwrap_or_default().to_string(),
        isbn: msg["ISBN"]
            .as_array()
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .and_then(crate::isbn::normalize),
        title,
        authors,
        year,
        entry_type,
        container_title,
        volume,
        issue,
        pages,
        publisher,
        abstract_text,
    }
}

fn map_type(t: &str) -> &'static str {
    match t {
        "journal-article" => "article",
        "proceedings-article" => "inproceedings",
        "book-chapter" => "incollection",
        "book" | "monograph" | "edited-book" | "reference-book" | "book-set" => "book",
        "dissertation" | "thesis" => "phdthesis",
        "report" | "report-component" => "techreport",
        _ => "misc",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journals_issues_and_figures_are_not_papers() {
        assert!(not_a_paper("journal").is_some());
        assert!(not_a_paper("journal-issue").is_some());
        assert!(not_a_paper("component").is_some());
        assert!(not_a_paper("journal-article").is_none());
        assert!(not_a_paper("book-chapter").is_none());
        assert!(not_a_paper("posted-content").is_none());
    }

    #[test]
    fn a_chapter_is_not_the_book() {
        assert!(is_whole_book("monograph"));
        assert!(is_whole_book("book"));
        assert!(is_whole_book("edited-book"));
        assert!(!is_whole_book("book-chapter"));
        assert!(!is_whole_book("journal-article"));
    }
}