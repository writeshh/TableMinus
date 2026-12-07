//! Imports a JSON or CSV file into a collection, as a background job like the SQL imports (`transfer/jobs.rs`).
//! JSON is an array of documents or one document per line (`mongoexport`'s two forms), in Extended JSON. CSV
//! fields become typed values where the text is plain (see [`csv_value`]). There is no transaction across
//! batches: documents already written stay when a later batch fails.

use crate::error::{Error, Result};
use crate::transfer::import::{self as sql_import, Conflict, CsvFormat, CsvReader, FileFormat, MAX_JSON, Preview};
use crate::transfer::jobs::{Job, Progress};
use mongodb::Collection;
use mongodb::bson::{Bson, Document, doc, oid::ObjectId};
use mongodb::error::{ErrorKind, InsertManyError};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// Documents per insert.
const BATCH: usize = 1000;
/// Documents the wizard shows.
const PREVIEW_DOCS: usize = 100;
/// The server's code for a duplicate key.
const DUPLICATE_KEY: i32 = 11000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub path: PathBuf,
    pub format: FileFormat,
    pub collection: String,
    /// Fields of the [`Preview`] and their names in the documents; None drops the field. Fields not listed keep
    /// their names.
    #[serde(default)]
    pub fields: Vec<(String, Option<String>)>,
    /// Duplicates are by `_id`. Stop keeps the documents before the duplicate.
    #[serde(default)]
    pub conflict: Conflict,
}

/// Reads a file's documents one at a time.
enum Source {
    /// A whole array, parsed at once (and capped); progress counts documents.
    Array {
        docs: std::vec::IntoIter<Value>,
        total: u64,
        done: u64,
    },
    /// One JSON value after another; progress counts bytes.
    Lines {
        values: serde_json::StreamDeserializer<'static, serde_json::de::IoRead<BufReader<File>>, Value>,
        size: u64,
    },
    Csv {
        r: CsvReader,
        f: CsvFormat,
        names: Vec<String>,
        size: u64,
    },
}

impl Source {
    fn open(path: &Path, format: &FileFormat) -> Result<Source> {
        let size =
            std::fs::metadata(path).map_err(|source| Error::File { path: path.display().to_string(), source })?.len();
        match format {
            FileFormat::Csv(f) => {
                let mut r = CsvReader::open(path, *f)?;
                let names = if f.header { r.record()?.unwrap_or_default() } else { vec![] };
                Ok(Source::Csv { r, f: *f, names, size })
            }
            FileFormat::Json => {
                let mut r = BufReader::new(sql_import::open(path)?);
                if r.fill_buf()?.starts_with("\u{feff}".as_bytes()) {
                    r.consume(3); // a UTF-8 byte order mark
                }
                if first_byte(&mut r)? == Some(b'[') {
                    if size > MAX_JSON {
                        return Err(Error::Invalid(
                            "a JSON array over 100 MB can't be imported; write one document per line instead",
                        ));
                    }
                    let docs: Vec<Value> = serde_json::from_reader(r).map_err(Error::JsonImport)?;
                    Ok(Source::Array { total: docs.len() as u64, docs: docs.into_iter(), done: 0 })
                } else {
                    Ok(Source::Lines { values: serde_json::Deserializer::from_reader(r).into_iter(), size })
                }
            }
        }
    }

    /// The next document, with the fields named as in the file; None at the end.
    fn next(&mut self) -> Result<Option<Document>> {
        let value = match self {
            Source::Array { docs, done, .. } => {
                let v = docs.next();
                *done += u64::from(v.is_some());
                v
            }
            Source::Lines { values, .. } => values.next().transpose().map_err(Error::JsonImport)?,
            Source::Csv { r, f, names, .. } => {
                let Some(record) = r.record()? else { return Ok(None) };
                let mut doc = Document::new();
                for (i, text) in record.into_iter().enumerate() {
                    let name =
                        names.get(i).filter(|n| !n.trim().is_empty()).cloned().unwrap_or(format!("column{}", i + 1));
                    if let Some(v) = csv_value(f, &name, text) {
                        doc.insert(name, v);
                    }
                }
                return Ok(Some(doc));
            }
        };
        let Some(value) = value else { return Ok(None) };
        match Bson::try_from(value) {
            Ok(Bson::Document(d)) => Ok(Some(d)),
            Ok(_) => Err(Error::Invalid("each JSON value must be a document: { \"field\": value, … }")),
            Err(e) => Err(Error::Mongo(format!("not Extended JSON: {e}"))),
        }
    }

    /// `(done, total)` for the job's progress.
    fn progress(&self) -> (u64, u64) {
        match self {
            Source::Array { total, done, .. } => (*done, *total),
            Source::Lines { values, size } => (values.byte_offset() as u64, *size),
            Source::Csv { r, size, .. } => (r.read, *size),
        }
    }
}

/// The first byte that isn't white space, left unread.
fn first_byte(r: &mut BufReader<File>) -> Result<Option<u8>> {
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Ok(None);
        }
        let blank = buf.iter().take_while(|b| b.is_ascii_whitespace()).count();
        if blank < buf.len() {
            return Ok(Some(buf[blank]));
        }
        let n = buf.len();
        r.consume(n);
    }
}

/// A CSV field as a value: an empty field is no field when `empty_is_null`; an `_id` of 24 hex digits is an
/// `ObjectId`; `true`, `false` and numbers written as Rust writes them are those (so `007` stays text); text that
/// starts with `{` or `[` and reads as Extended JSON is that; anything else is a string.
fn csv_value(f: &CsvFormat, name: &str, text: String) -> Option<Bson> {
    if text.is_empty() && f.empty_is_null {
        return None;
    }
    if name == "_id"
        && let Ok(id) = ObjectId::parse_str(&text)
    {
        return Some(Bson::ObjectId(id));
    }
    match text.as_str() {
        "true" => return Some(Bson::Boolean(true)),
        "false" => return Some(Bson::Boolean(false)),
        _ => {}
    }
    if let Ok(n) = text.parse::<i64>()
        && n.to_string() == text
    {
        return Some(i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32));
    }
    if let Ok(n) = text.parse::<f64>()
        && n.is_finite()
        && n.to_string() == text
    {
        return Some(Bson::Double(n));
    }
    if text.starts_with(['{', '['])
        && let Ok(v) = serde_json::from_str::<Value>(&text)
        && let Ok(b) = Bson::try_from(v)
    {
        return Some(b);
    }
    Some(Bson::String(text))
}

/// The fields and first documents of a file, as the import would read them.
pub fn preview(path: &Path, format: &FileFormat) -> Result<Preview> {
    if matches!(format, FileFormat::Csv(_)) {
        return sql_import::preview(path, format);
    }
    let mut source = Source::open(path, format)?;
    let mut docs = Vec::new();
    while docs.len() < PREVIEW_DOCS {
        let Some(d) = source.next()? else { break };
        docs.push(d);
    }
    let mut fields: Vec<String> = Vec::new();
    for key in docs.iter().flat_map(Document::keys) {
        if !fields.contains(key) {
            fields.push(key.clone());
        }
    }
    let rows = docs.iter().map(|d| fields.iter().map(|k| d.get(k).and_then(super::export::cell)).collect()).collect();
    Ok(Preview { fields, rows })
}

/// Renames and drops fields as the wizard says.
fn renamed(doc: Document, names: &HashMap<&str, Option<&str>>) -> Document {
    if names.is_empty() {
        return doc;
    }
    let mut out = Document::new();
    for (k, v) in doc {
        match names.get(k.as_str()) {
            Some(Some(to)) => {
                out.insert(*to, v);
            }
            Some(None) => {}
            None => {
                out.insert(k, v);
            }
        }
    }
    out
}

/// Writes one batch and empties it; returns the documents written.
async fn write(collection: &Collection<Document>, batch: &mut Vec<Document>, conflict: Conflict) -> Result<u64> {
    if batch.is_empty() {
        return Ok(0);
    }
    let sent = batch.len() as u64;
    let docs = std::mem::take(batch);
    match conflict {
        Conflict::Stop => {
            collection.insert_many(docs).await?;
            Ok(sent)
        }
        Conflict::Skip => {
            match collection.insert_many(docs).ordered(false).await {
                Ok(_) => Ok(sent),
                Err(e) => match &*e.kind {
                    ErrorKind::InsertMany(InsertManyError {
                        write_errors: Some(w), write_concern_error: None, ..
                    }) if w.iter().all(|w| w.code == DUPLICATE_KEY) => Ok(sent - w.len() as u64),
                    _ => Err(e.into()),
                },
            }
        }
        // ponytail: one round trip per document; client.bulk_write batches these, but needs MongoDB 8.
        Conflict::Update => {
            for d in docs {
                match d.get("_id").cloned() {
                    Some(id) => {
                        collection.replace_one(doc! { "_id": id }, d).upsert(true).await?;
                    }
                    None => {
                        collection.insert_one(d).await?;
                    }
                }
            }
            Ok(sent)
        }
    }
}

/// Imports every document of the file; returns the documents written.
pub async fn run(db: &mongodb::Database, imp: &Import, job: &Job) -> Result<u64> {
    if imp.collection.trim().is_empty() {
        return Err(Error::Invalid("name the collection"));
    }
    let names: HashMap<&str, Option<&str>> =
        imp.fields.iter().map(|(from, to)| (from.as_str(), to.as_deref().filter(|t| !t.is_empty()))).collect();
    let kept: Vec<&str> = names.values().filter_map(|t| *t).collect();
    if kept.iter().enumerate().any(|(i, n)| kept[..i].contains(n)) {
        return Err(Error::Invalid("two fields get the same name"));
    }
    if !names.is_empty() && kept.is_empty() {
        return Err(Error::Invalid("keep at least one field"));
    }
    let collection = db.collection::<Document>(&imp.collection);
    let mut source = Source::open(&imp.path, &imp.format)?;
    let mut batch = Vec::with_capacity(BATCH);
    let mut written = 0;
    let report = |source: &Source, written| {
        let (done, total) = source.progress();
        job.report(Progress { items: 1, done, total: Some(total), rows: written, ..Progress::default() });
    };
    while let Some(d) = source.next()? {
        job.check()?;
        batch.push(renamed(d, &names));
        if batch.len() == BATCH {
            written += write(&collection, &mut batch, imp.conflict).await?;
            report(&source, written);
        }
    }
    written += write(&collection, &mut batch, imp.conflict).await?;
    report(&source, written);
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::{Import, Source, csv_value, preview, renamed, run};
    use crate::transfer::import::{Conflict, CsvFormat, FileFormat};
    use crate::transfer::jobs::Job;
    use mongodb::bson::{Bson, Document, doc, oid::ObjectId};
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn file(name: &str, text: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tableminus-{}-mongo-import", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn csv() -> CsvFormat {
        CsvFormat { delimiter: ',', quote: '"', header: true, empty_is_null: true }
    }

    fn all(path: &std::path::Path, format: &FileFormat) -> Vec<Document> {
        let mut s = Source::open(path, format).unwrap();
        std::iter::from_fn(|| s.next().unwrap()).collect()
    }

    #[test]
    fn json_should_read_an_array_or_one_document_per_line_as_extended_json() {
        let array =
            file("array.json", "\u{feff} [{\"_id\": {\"$oid\": \"65a1b2c3d4e5f60718293a4b\"}, \"n\": 1}, {\"n\": 2}]");
        let lines = file("lines.json", "{\"d\": {\"$date\": \"2023-11-14T22:13:20Z\"}}\n{\"n\": 2.5}\n");
        let id = ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        assert_eq!(all(&array, &FileFormat::Json), vec![doc! { "_id": id, "n": 1 }, doc! { "n": 2 }]);
        let docs = all(&lines, &FileFormat::Json);
        assert!(matches!(docs[0].get("d"), Some(Bson::DateTime(_))));
        assert_eq!(docs[1], doc! { "n": 2.5 });
        let p = preview(&array, &FileFormat::Json).unwrap();
        assert_eq!(p.fields, ["_id", "n"]);
        assert_eq!(p.rows[1], [None, Some("2".into())]);
    }

    #[test]
    fn json_should_refuse_values_that_are_not_documents() {
        let path = file("numbers.json", "[1, 2]");
        let mut s = Source::open(&path, &FileFormat::Json).unwrap();
        assert!(s.next().is_err());
    }

    #[test]
    fn csv_should_type_plain_values_and_drop_empty_fields() {
        let path = file(
            "pets.csv",
            "_id,name,age,zip,tags,\n65a1b2c3d4e5f60718293a4b,\"Rex, Jr.\",3,007,\"[\"\"a\"\"]\",x\n2,,1.5,,true,\n",
        );
        let id = ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        let docs = all(&path, &FileFormat::Csv(csv()));
        assert_eq!(
            docs[0],
            doc! { "_id": id, "name": "Rex, Jr.", "age": 3, "zip": "007", "tags": ["a"], "column6": "x" }
        );
        assert_eq!(docs[1], doc! { "_id": 2, "age": 1.5, "tags": true });
    }

    #[test]
    fn csv_value_should_keep_text_that_only_looks_typed() {
        let f = csv();
        assert_eq!(
            csv_value(&f, "name", "65a1b2c3d4e5f60718293a4b".into()),
            Some(Bson::String("65a1b2c3d4e5f60718293a4b".into()))
        );
        assert_eq!(csv_value(&f, "n", "+1".into()), Some(Bson::String("+1".into())));
        assert_eq!(csv_value(&f, "n", "1.50".into()), Some(Bson::String("1.50".into())));
        assert_eq!(csv_value(&f, "n", "{oops".into()), Some(Bson::String("{oops".into())));
        assert_eq!(csv_value(&f, "n", "9999999999".into()), Some(Bson::Int64(9_999_999_999)));
        let keep = CsvFormat { empty_is_null: false, ..f };
        assert_eq!(csv_value(&keep, "n", String::new()), Some(Bson::String(String::new())));
    }

    #[test]
    fn renamed_should_rename_drop_and_keep_unlisted_fields() {
        let names = HashMap::from([("a", Some("b")), ("c", None)]);
        assert_eq!(renamed(doc! { "a": 1, "c": 2, "d": 3 }, &names), doc! { "b": 1, "d": 3 });
    }

    /// Imports into a scratch database, as the export test does (export.rs).
    #[test]
    #[ignore = "needs a local MongoDB"]
    fn run_should_insert_skip_and_update_duplicates() {
        tauri::async_runtime::block_on(async {
            let url = std::env::var("DBM_MONGO_URL")
                .unwrap_or_else(|_| "mongodb://tm:testpass@127.0.0.1:27018/?authSource=admin".into());
            let client = mongodb::Client::with_uri_str(&url).await.unwrap();
            let db = client.database(&format!("dbm_import_{}", std::process::id()));
            let path = file("run.json", "{\"_id\": 1, \"n\": \"one\"}\n{\"_id\": 2, \"n\": \"two\"}\n");
            let import = |conflict, fields: Vec<(String, Option<String>)>| Import {
                path: path.clone(),
                format: FileFormat::Json,
                collection: "pets".into(),
                fields,
                conflict,
            };
            let pets = db.collection::<Document>("pets");
            let first = run(&db, &import(Conflict::Stop, vec![]), &Job::quiet()).await;
            pets.update_one(doc! { "_id": 1 }, doc! { "$set": { "n": "changed" } }).await.unwrap();
            let again = run(&db, &import(Conflict::Stop, vec![]), &Job::quiet()).await;
            let skipped = run(&db, &import(Conflict::Skip, vec![]), &Job::quiet()).await;
            let kept = pets.find_one(doc! { "_id": 1 }).await.unwrap();
            let renamed = vec![("n".into(), Some("name".into()))];
            let updated = run(&db, &import(Conflict::Update, renamed), &Job::quiet()).await;
            let replaced = pets.find_one(doc! { "_id": 1 }).await.unwrap();
            db.drop().await.unwrap();
            assert_eq!(first.unwrap(), 2);
            assert!(again.is_err());
            assert_eq!(skipped.unwrap(), 0);
            assert_eq!(kept, Some(doc! { "_id": 1, "n": "changed" }));
            assert_eq!(updated.unwrap(), 2);
            assert_eq!(replaced, Some(doc! { "_id": 1, "name": "one" }));
        });
    }
}
