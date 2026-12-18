use crate::{bibtex, discover, metadata, pdf, search};
use anyhow::Context;
use colored::Colorize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub fn scan(tags: &[String]) -> anyhow::Result<()> {
    ensure_dirs()?;
    let mut db = bibtex::BibDatabase::load(Path::new(bibtex::LITERATURE_FILE))?;
    let idx = search::open_or_create()?;

    let incoming = PathBuf::from("./incoming");
    let pdfs: Vec<PathBuf> = std::fs::read_dir(&incoming)
        .with_context(|| "reading ./incoming")?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str()) == Some("pdf"))
        .collect();

    for path in pdfs {
        eprintln!("processing: {}", path.display());
        match process_pdf(&path, None, None, tags, &mut db, &idx) {
            Ok(()) => {}
            Err(e) => eprintln!("  error: {e}"),
        }
    }

    db.write(Path::new(bibtex::LITERATURE_FILE))?;
    Ok(())
}

/// Manually file a pdf whose identifier fflit could not work out itself.
pub fn add_manually(
    path: &Path,
    doi: Option<&str>,
    isbn: Option<&str>,
    tags: &[String],
) -> anyhow::Result<()> {
    ensure_dirs()?;
    let mut db = bibtex::BibDatabase::load(Path::new(bibtex::LITERATURE_FILE))?;
    let idx = search::open_or_create()?;
    process_pdf(path, doi, isbn, tags, &mut db, &idx)?;
    db.write(Path::new(bibtex::LITERATURE_FILE))?;
    Ok(())
}

fn process_pdf(
    path: &Path,
    doi_override: Option<&str>,
    isbn_override: Option<&str>,
    tags: &[String],
    db: &mut bibtex::BibDatabase,
    idx: &search::SearchIndex,
) -> anyhow::Result<()> {
    // 1. SHA-256 duplicate check
    let sha = sha256_file(path)?;
    if let Some(existing) = db.key_for_sha256(&sha) {
        eprintln!("  duplicate (sha256) of @{existing} — moving to ./duplicates/");
        move_file(path, "./duplicates")?;
        return Ok(());
    }

    // 2. What paper is this?
    let meta = match identify(path, doi_override, isbn_override, db) {
        Identified::Work { meta, how } => {
            eprintln!("  {how}");
            meta
        }
        Identified::Duplicate { what, existing } => {
            eprintln!("  duplicate {what} of @{existing} — moving to ./duplicates/");
            move_file(path, "./duplicates")?;
            return Ok(());
        }
        Identified::Unknown { why, guess } => {
            eprintln!("  {why} — moving to ./failed_pdfs/");
            if let Some(g) = guess {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file.pdf");
                eprintln!("  {}", g.describe(&format!("fflit add ./failed_pdfs/{name}")));
            }
            move_file(path, "./failed_pdfs")?;
            return Ok(());
        }
    };
    file_work(path, &meta, sha, tags, db, idx)?;
    Ok(())
}

/// Replace an entry that was filed under the wrong identity — usually one of
/// the `Unknown0…` entries left by a figure or journal DOI. The pdf stays, the
/// entry is rebuilt from the given DOI or ISBN, or from identifying the pdf
/// afresh when neither is given. Tags carry over; anything else edited into
/// the entry by hand does not. Nothing is changed unless it all works.
pub fn readd(
    key: &str,
    doi: Option<&str>,
    isbn: Option<&str>,
    tags: &[String],
) -> anyhow::Result<()> {
    ensure_dirs()?;
    let mut db = bibtex::BibDatabase::load(Path::new(bibtex::LITERATURE_FILE))?;
    let Some(old) = db.remove(key) else {
        match db.find_ignore_case(key) {
            Some(k) => anyhow::bail!("no entry @{key} in {} — did you mean @{k}?", bibtex::LITERATURE_FILE),
            None => anyhow::bail!("no entry @{key} in {}", bibtex::LITERATURE_FILE),
        }
    };
    let pdf = PathBuf::from(format!("./pdfs/{key}.pdf"));
    if !pdf.exists() {
        anyhow::bail!("@{key} has no pdf at {} to re-identify", pdf.display());
    }

    eprintln!("re-identifying: {}", pdf.display());
    // the old entry is already out of `db`, so its own DOI does not count as
    // a duplicate of itself
    let meta = match identify(&pdf, doi, isbn, &db) {
        Identified::Work { meta, how } => {
            eprintln!("  {how}");
            meta
        }
        Identified::Duplicate { what, existing } => anyhow::bail!(
            "{what} is already in the library as @{existing} — nothing changed \
             (if @{key} is a second copy of it, delete the entry and its pdf by hand)"
        ),
        Identified::Unknown { why, guess } => {
            if let Some(g) = guess {
                eprintln!("  {}", g.describe(&format!("fflit readd {key}")));
            }
            anyhow::bail!("{why} — nothing changed");
        }
    };

    let mut all_tags = old.keywords();
    for t in tags {
        if !all_tags.iter().any(|o| o.eq_ignore_ascii_case(t)) {
            all_tags.push(t.clone());
        }
    }

    let idx = search::open_or_create()?;
    search::remove_document(&idx, key)?;
    let sha = sha256_file(&pdf)?;
    let new_key = file_work(&pdf, &meta, sha, &all_tags, &mut db, &idx)?;
    db.write(Path::new(bibtex::LITERATURE_FILE))?;
    if new_key != key {
        eprintln!("  {}: @{key} is now @{new_key} — update any documents citing it", "note".yellow());
    }
    Ok(())
}

/// Give an identified pdf its key, its entry, its place in ./pdfs/ and in the
/// search index. Returns the key.
fn file_work(
    path: &Path,
    meta: &metadata::WorkMetadata,
    sha: String,
    tags: &[String],
    db: &mut bibtex::BibDatabase,
    idx: &search::SearchIndex,
) -> anyhow::Result<String> {
    let doi_str = meta.doi.clone();

    // 3. BibTeX key
    let first_family = meta
        .authors
        .first()
        .and_then(|a| a.family.as_deref())
        .unwrap_or("Unknown");
    let year = meta.year.unwrap_or(0);
    let key = db.generate_key(first_family, year, &meta.title);

    // 4. Build fields in canonical order
    let mut fields: Vec<(String, String)> = Vec::new();
    fields.push(("author".into(), format_authors(&meta.authors)));
    fields.push(("title".into(), meta.title.clone()));
    if let Some(y) = meta.year {
        fields.push(("year".into(), y.to_string()));
    }
    if !doi_str.is_empty() {
        fields.push(("doi".into(), doi_str.clone()));
    }
    if let Some(i) = &meta.isbn {
        fields.push(("isbn".into(), i.clone()));
    }

    let ct_key = match meta.entry_type.as_str() {
        "inproceedings" | "incollection" => "booktitle",
        _ => "journal",
    };
    if let Some(ct) = &meta.container_title {
        fields.push((ct_key.into(), ct.clone()));
    }
    if let Some(v) = &meta.volume {
        fields.push(("volume".into(), v.clone()));
    }
    if let Some(n) = &meta.issue {
        fields.push(("number".into(), n.clone()));
    }
    if let Some(p) = &meta.pages {
        fields.push(("pages".into(), p.clone()));
    }
    if let Some(pub_) = &meta.publisher {
        fields.push(("publisher".into(), pub_.clone()));
    }
    if let Some(abs) = &meta.abstract_text {
        fields.push(("abstract".into(), abs.clone()));
    }
    if !tags.is_empty() {
        fields.push(("keywords".into(), tags.join(", ")));
    }
    fields.push(("sha256".into(), sha));

    // 5. Move PDF into place
    let dest = PathBuf::from(format!("./pdfs/{}.pdf", key));
    std::fs::rename(path, &dest)
        .with_context(|| format!("moving {} to {}", path.display(), dest.display()))?;

    // 6. Add to database + index
    db.add(bibtex::BibEntry {
        entry_type: meta.entry_type.clone(),
        key: key.clone(),
        fields,
    });

    let authors_str = meta
        .authors
        .iter()
        .filter_map(|a| a.family.as_deref())
        .collect::<Vec<_>>()
        .join(", ");
    search::add_document(idx, &key, &meta.title, &authors_str, &tags.join(", "), &dest)?;

    eprintln!(
        "  added → ./pdfs/{key}.pdf{} - refer to it as @{key}",
        match tags.is_empty() {
            true => String::new(),
            false => format!(" [{}]", tags.join(", ")),
        }
    );
    Ok(key)
}

/// The outcome of working out what a pdf is.
enum Identified {
    Work { meta: metadata::WorkMetadata, how: String },
    /// `existing` is the citation key of the entry already in the database
    Duplicate { what: String, existing: String },
    Unknown { why: String, guess: Option<Guess> },
}

/// A title page match close enough to be worth a human glance.
struct Guess {
    score: f32,
    doi: String,
    title: String,
}

impl Guess {
    /// `command` is what to run to accept it, short of the `--doi`.
    fn describe(&self, command: &str) -> String {
        format!(
            "{}: {:.0}% {} \"{}\" — {command} --doi {}",
            "guess".yellow(),
            self.score * 100.0,
            self.doi.cyan(),
            truncate(&self.title, 60),
            self.doi
        )
    }
}

/// Identifier printed in the file → ISBN on its copyright page → a DOI from
/// deeper in the document → asking CrossRef what the title page is. Anything
/// the file did not state about itself gets checked before it is believed.
fn identify(path: &Path, doi_override: Option<&str>, isbn_override: Option<&str>, db: &bibtex::BibDatabase) -> Identified {
    if let Some(given) = doi_override {
        let doi = pdf::paper_doi(&normalize_doi(given));
        if doi != normalize_doi(given) {
            eprintln!("  {}: {given} is part of a paper, using the paper's {doi}", "note".yellow());
        }
        if let Some(existing) = db.key_for_doi(&doi) {
            return Identified::Duplicate { what: format!("DOI {doi}"), existing: existing.into() };
        }
        return match metadata::fetch(&doi) {
            Ok(meta) => Identified::Work { meta, how: format!("doi {doi} (given)") },
            Err(e) => Identified::Unknown { why: format!("metadata fetch failed ({e})"), guess: None },
        };
    }
    if let Some(raw) = isbn_override {
        let Some(isbn) = crate::isbn::normalize(raw) else {
            return Identified::Unknown { why: format!("{raw} is not a valid ISBN"), guess: None };
        };
        if let Some(existing) = db.key_for_isbn(&isbn) {
            return Identified::Duplicate { what: format!("ISBN {isbn}"), existing: existing.into() };
        }
        return match metadata::fetch_isbn(&isbn) {
            Ok(meta) => Identified::Work { meta, how: format!("isbn {isbn} (given)") },
            Err(e) => Identified::Unknown { why: format!("metadata fetch failed ({e})"), guess: None },
        };
    }

    // the title page is both a source of identifiers and the yardstick for
    // everything that is not printed in the file itself
    let front = pdf::page_text(path, 1, 1).unwrap_or_default();
    let doi_hit = pdf::extract_doi(path).ok();

    // 1. a DOI the document states about itself
    if let Some(hit) = doi_hit.as_ref().filter(|h| h.trusted) {
        if let Some(existing) = db.key_for_doi(&hit.doi) {
            return Identified::Duplicate { what: format!("DOI {}", hit.doi), existing: existing.into() };
        }
        match metadata::fetch(&hit.doi) {
            Ok(meta) => {
                return Identified::Work { meta, how: format!("doi {} ({})", hit.doi, hit.source) }
            }
            Err(e) => eprintln!("  {}: {} did not resolve ({e})", "note".yellow(), hit.doi),
        }
    }

    // 2. an ISBN on the copyright page — a book identifies itself this way
    for isbn in crate::isbn::find_all(&pdf::front_matter_text(path)) {
        if let Some(existing) = db.key_for_isbn(&isbn) {
            return Identified::Duplicate { what: format!("ISBN {isbn}"), existing: existing.into() };
        }
        match metadata::fetch_isbn(&isbn) {
            Ok(mut meta) => {
                // record the identifier that actually found it, even when the
                // registry lists a different edition
                meta.isbn.get_or_insert_with(|| isbn.clone());
                return Identified::Work { meta, how: format!("isbn {isbn} (front matter)") };
            }
            Err(e) => eprintln!("  {}: isbn {isbn} did not resolve ({e})", "note".yellow()),
        }
    }

    // 3. a DOI from the body, believed only if it describes the title page
    if let Some(hit) = doi_hit.as_ref().filter(|h| !h.trusted) {
        if let Some(existing) = db.key_for_doi(&hit.doi) {
            return Identified::Duplicate { what: format!("DOI {}", hit.doi), existing: existing.into() };
        }
        match metadata::fetch(&hit.doi) {
            Ok(meta) if discover::confirms(&meta, &front) => {
                return Identified::Work { meta, how: format!("doi {} ({})", hit.doi, hit.source) }
            }
            Ok(_) => eprintln!(
                "  {}: {} from {} looks like a citation, not this paper",
                "note".yellow(),
                hit.doi,
                hit.source
            ),
            Err(e) => eprintln!("  {}: {} did not resolve ({e})", "note".yellow(), hit.doi),
        }
    }

    // 4. no identifier in the file: ask what this title page is
    let candidate = match discover::by_title_page(&front, pdf::info_title(path).as_deref()) {
        Ok(c) => c,
        Err(e) => {
            return Identified::Unknown { why: format!("no identifier in the pdf, and the search failed ({e})"), guess: None }
        }
    };

    let Some(candidate) = candidate else {
        return Identified::Unknown { why: "no identifier found, and no match on the title page".into(), guess: None };
    };

    if let Some(existing) = db.key_for_doi(&candidate.meta.doi) {
        return Identified::Duplicate { what: format!("DOI {}", candidate.meta.doi), existing: existing.into() };
    }

    if discover::accepted(&candidate) {
        let how = format!(
            "doi {} (title page, {:.0}% match to \"{}\")",
            candidate.meta.doi,
            candidate.score * 100.0,
            truncate(&candidate.meta.title, 60)
        );
        return Identified::Work { meta: candidate.meta, how };
    }

    // close enough to be worth a human glance, not close enough to file
    Identified::Unknown {
        why: "no identifier found, and the best title match is not convincing".into(),
        guess: Some(Guess {
            score: candidate.score,
            doi: candidate.meta.doi,
            title: candidate.meta.title,
        }),
    }
}

fn truncate(s: &str, max: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.chars().count() <= max {
        true => flat,
        false => flat.chars().take(max - 1).collect::<String>() + "…",
    }
}

fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("reading {}", path.display()))?;
    Ok(hex::encode(Sha256::digest(&bytes)))
}

fn move_file(path: &Path, dest_dir: &str) -> anyhow::Result<()> {
    let fname = path
        .file_name()
        .with_context(|| "path has no filename")?;
    let dest = Path::new(dest_dir).join(fname);
    std::fs::rename(path, &dest)
        .with_context(|| format!("moving {} to {}", path.display(), dest.display()))?;
    Ok(())
}

fn ensure_dirs() -> anyhow::Result<()> {
    for dir in &["./incoming", "./pdfs", "./failed_pdfs", "./duplicates"] {
        std::fs::create_dir_all(dir)?;
    }
    Ok(())
}

pub fn format_authors(authors: &[metadata::Author]) -> String {
    authors
        .iter()
        .map(|a| match (&a.family, &a.given) {
            (Some(f), Some(g)) => format!("{f}, {g}"),
            (Some(f), None) => f.clone(),
            (None, Some(g)) => g.clone(),
            (None, None) => "Unknown".into(),
        })
        .collect::<Vec<_>>()
        .join(" and ")
}

fn normalize_doi(s: &str) -> String {
    s.trim_start_matches("https://doi.org/")
        .trim_start_matches("http://doi.org/")
        .trim_start_matches("doi:")
        .to_string()
}
