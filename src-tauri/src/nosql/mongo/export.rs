//! Exports collections to JSON or CSV files, as a background job like the SQL exports (`transfer/jobs.rs`). Each
//! file is written beside its path and renamed once it is whole, gzipped when asked.

use crate::error::{Error, Result};
use crate::transfer::export::{Csv, Out, csv_field, eol, temp_path};
use crate::transfer::jobs::{Job, Progress};
use futures_util::TryStreamExt;
use mongodb::bson::{Bson, Document};
use serde::Deserialize;
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

/// How often a job reports its progress, in documents.
const REPORT_EVERY: u64 = 1000;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Export {
    pub items: Vec<Item>,
    pub format: Format,
    #[serde(default)]
    pub gzip: bool,
}

/// One collection, into one file.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub path: PathBuf,
    pub collection: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Format {
    /// An array of the documents as relaxed Extended JSON, one per line, which `mongoimport --jsonArray` reads.
    Json,
    /// One column per top-level field, in the order the fields first appear.
    Csv(Csv),
}

/// Writes every item; returns the documents written in all.
pub async fn run(db: &mongodb::Database, export: &Export, job: &Job) -> Result<u64> {
    let mut written = 0;
    for (i, item) in export.items.iter().enumerate() {
        let collection = db.collection::<Document>(&item.collection);
        let progress = Progress {
            item: i + 1,
            items: export.items.len(),
            total: collection.estimated_document_count().await.ok(),
            rows: written,
            ..Progress::default()
        };
        job.report(progress);
        let fields = match &export.format {
            Format::Csv(_) => fields(&collection, job).await?,
            Format::Json => vec![],
        };
        let tmp = temp_path(&item.path);
        let done = async {
            let buf = BufWriter::new(File::create(&tmp)?);
            let mut out = if export.gzip {
                Out::Gzip(flate2::write::GzEncoder::new(buf, flate2::Compression::default()))
            } else {
                Out::Plain(buf)
            };
            let mut docs = collection.find(Document::new()).await?;
            let mut n = 0u64;
            match &export.format {
                Format::Json => out.write_all(b"[")?,
                Format::Csv(o) if o.header => {
                    let line: Vec<String> = fields.iter().map(|f| csv_field(o, Some(f))).collect();
                    write!(out, "{}{}", line.join(&o.delimiter.to_string()), eol(o))?;
                }
                Format::Csv(_) => {}
            }
            while let Some(doc) = docs.try_next().await? {
                job.check()?;
                match &export.format {
                    Format::Json => {
                        let json = serde_json::to_string(&Bson::Document(doc).into_relaxed_extjson())?;
                        write!(out, "{}{json}", if n == 0 { "\n" } else { ",\n" })?;
                    }
                    Format::Csv(o) => {
                        let line: Vec<String> =
                            fields.iter().map(|f| csv_field(o, doc.get(f).and_then(cell).as_deref())).collect();
                        write!(out, "{}{}", line.join(&o.delimiter.to_string()), eol(o))?;
                    }
                }
                n += 1;
                if n.is_multiple_of(REPORT_EVERY) {
                    job.report(Progress { done: n, rows: written + n, ..progress });
                }
            }
            if matches!(export.format, Format::Json) {
                out.write_all(if n == 0 { b"]\n" } else { b"\n]\n" })?;
            }
            job.report(Progress { done: n, rows: written + n, ..progress });
            out.finish()?;
            Ok::<_, Error>(n)
        }
        .await;
        match done {
            Ok(n) => {
                std::fs::rename(&tmp, &item.path)
                    .map_err(|source| Error::Write { path: item.path.display().to_string(), source })?;
                written += n;
            }
            Err(e) => {
                // The export's own error is the one worth reporting; a leftover temp file is only clutter.
                let _ = std::fs::remove_file(&tmp);
                return Err(match e {
                    Error::Io(source) => Error::Write { path: item.path.display().to_string(), source },
                    e => e,
                });
            }
        }
    }
    Ok(written)
}

/// The top-level fields of every document, in the order they first appear: the CSV's columns.
// ponytail: reads the collection twice (fields, then rows); sample the fields if that is too slow on big ones.
async fn fields(collection: &mongodb::Collection<Document>, job: &Job) -> Result<Vec<String>> {
    let (mut fields, mut seen) = (vec![], HashSet::new());
    let mut docs = collection.find(Document::new()).await?;
    while let Some(doc) = docs.try_next().await? {
        job.check()?;
        for key in doc.keys() {
            if seen.insert(key.clone()) {
                fields.push(key.clone());
            }
        }
    }
    Ok(fields)
}

/// A value as CSV text: strings as they are, IDs as their hex, dates in ISO 8601, numbers and booleans as
/// written, and anything else (documents, arrays, binary) as relaxed Extended JSON. Null and missing are None.
pub(super) fn cell(v: &Bson) -> Option<String> {
    Some(match v {
        Bson::Null | Bson::Undefined => return None,
        Bson::String(s) | Bson::Symbol(s) => s.clone(),
        Bson::ObjectId(id) => id.to_hex(),
        Bson::DateTime(d) => d.try_to_rfc3339_string().unwrap_or_else(|_| d.timestamp_millis().to_string()),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(n) => n.to_string(),
        Bson::Decimal128(n) => n.to_string(),
        Bson::Boolean(b) => b.to_string(),
        other => other.clone().into_relaxed_extjson().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::{Export, Format, Item, cell, run};
    use crate::transfer::jobs::Job;
    use mongodb::bson::{Bson, DateTime, doc, oid::ObjectId};

    /// Exports a scratch collection as JSON and as CSV. `DBM_MONGO_URL` (with its password in it) points elsewhere
    /// than `scripts/test-env.sh`'s server.
    #[test]
    #[ignore = "needs a local MongoDB"]
    fn run_should_write_json_and_csv_files() {
        tauri::async_runtime::block_on(async {
            let url = std::env::var("DBM_MONGO_URL")
                .unwrap_or_else(|_| "mongodb://tm:testpass@127.0.0.1:27018/?authSource=admin".into());
            let client = mongodb::Client::with_uri_str(&url).await.unwrap();
            let db = client.database(&format!("dbm_export_{}", std::process::id()));
            let id = ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
            db.collection("pets")
                .insert_many([doc! { "_id": id, "name": "Rex, Jr." }, doc! { "_id": 2, "age": 3, "tags": ["a"] }])
                .await
                .unwrap();
            let dir = std::env::temp_dir().join(format!("tableminus-{}-mongo-export", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let (json, csv) = (dir.join("pets.json"), dir.join("pets.csv"));
            let options = serde_json::json!({ "delimiter": ",", "quote_all": false, "crlf": false, "header": true,
                "null_empty": true, "quote": "\"", "decimal": "." });
            let export = |path: &std::path::PathBuf, format| Export {
                items: vec![Item { path: path.clone(), collection: "pets".into() }],
                format,
                gzip: false,
            };
            let wrote = run(&db, &export(&json, Format::Json), &Job::quiet()).await;
            let csv_format = Format::Csv(serde_json::from_value(options).unwrap());
            let wrote_csv = run(&db, &export(&csv, csv_format), &Job::quiet()).await;
            db.drop().await.unwrap();
            assert_eq!(wrote.unwrap(), 2);
            assert_eq!(wrote_csv.unwrap(), 2);
            let docs: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&json).unwrap()).unwrap();
            assert_eq!(docs[0]["_id"]["$oid"], "65a1b2c3d4e5f60718293a4b");
            assert_eq!(docs[1]["tags"], serde_json::json!(["a"]));
            assert_eq!(
                std::fs::read_to_string(&csv).unwrap(),
                "_id,name,age,tags\n65a1b2c3d4e5f60718293a4b,\"Rex, Jr.\",,\n2,,3,\"[\"\"a\"\"]\"\n"
            );
        });
    }

    #[test]
    fn cell_should_write_plain_values_as_text_and_the_rest_as_json() {
        let id = ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        assert_eq!(cell(&Bson::ObjectId(id)).as_deref(), Some("65a1b2c3d4e5f60718293a4b"));
        assert_eq!(cell(&Bson::String("a,b".into())).as_deref(), Some("a,b"));
        assert_eq!(cell(&Bson::Int64(7)).as_deref(), Some("7"));
        assert_eq!(cell(&Bson::Double(1.5)).as_deref(), Some("1.5"));
        assert_eq!(cell(&Bson::Boolean(true)).as_deref(), Some("true"));
        assert_eq!(cell(&Bson::Null), None);
        let date = DateTime::from_millis(1_700_000_000_000);
        assert_eq!(cell(&Bson::DateTime(date)).as_deref(), Some("2023-11-14T22:13:20Z"));
        assert_eq!(cell(&Bson::Document(doc! { "a": 1, "b": [1, 2] })).as_deref(), Some(r#"{"a":1,"b":[1,2]}"#));
    }
}
