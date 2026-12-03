//! Domain library (§11): import md/txt/pdf → ~400-token chunks (overlap 50) → FTS5. No embeddings in v1:
//! retrieval goes through `Retriever` so sqlite-vec can be plugged in later.
use crate::db::now;
use anyhow::Result;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const CHUNK_CHARS: usize = 1280; // ≈ 400 tokens at 3.2 chars/token
const OVERLAP_CHARS: usize = 160; // ≈ 50 tokens

pub struct LibHit {
    pub doc: i64,
    pub chunk: i64,
    pub title: String,
    pub year: Option<i64>,
    pub arxiv: Option<String>,
    pub snippet: String,
}

pub trait Retriever {
    fn search(&self, c: &Connection, q: &str, collection: Option<&str>, k: usize) -> Result<Vec<LibHit>>;
}

pub struct Fts5;

impl Retriever for Fts5 {
    fn search(&self, c: &Connection, q: &str, collection: Option<&str>, k: usize) -> Result<Vec<LibHit>> {
        let Some(fq) = crate::knowledge::fts_query(q) else { return Ok(vec![]) };
        let terms: Vec<String> = fq.split(" OR ").map(|t| t.trim_matches('"').to_string()).collect();
        let mut st = c.prepare(
            "SELECT d.id,ch.ord,COALESCE(d.title,''),d.year,d.arxiv_id,ch.text FROM library_fts JOIN library_chunks ch ON ch.id=library_fts.rowid JOIN library_docs d ON d.id=ch.doc_id
             WHERE library_fts MATCH ?1 AND (?2 IS NULL OR d.collection=?2) ORDER BY bm25(library_fts) LIMIT ?3",
        )?;
        let hits = st
            .query_map(params![fq, collection, k as i64], |r| {
                let text: String = r.get(5)?;
                Ok(LibHit { doc: r.get(0)?, chunk: r.get(1)?, title: r.get(2)?, year: r.get(3)?, arxiv: r.get(4)?, snippet: snippet(&text, &terms) })
            })?
            .flatten()
            .collect();
        Ok(hits)
    }
}

/// ~300 chars around the first query term.
fn snippet(text: &str, terms: &[String]) -> String {
    let low = text.to_lowercase();
    let pos = terms.iter().filter_map(|t| low.find(t.as_str())).min().unwrap_or(0);
    let chars: Vec<char> = text.chars().collect();
    let cpos = low[..pos.min(low.len())].chars().count();
    let start = cpos.saturating_sub(80);
    let s: String = chars[start..(start + 300).min(chars.len())].iter().collect();
    format!("{}{}…", if start > 0 { "…" } else { "" }, s.split_whitespace().collect::<Vec<_>>().join(" "))
}

pub fn render(h: &LibHit) -> String {
    let meta = [h.year.map(|y| y.to_string()), h.arxiv.as_ref().map(|a| format!("arXiv {a}"))].into_iter().flatten().collect::<Vec<_>>().join(", ");
    format!("[{}:{}] {}{} — {}", h.doc, h.chunk, h.title, if meta.is_empty() { String::new() } else { format!(" ({meta})") }, h.snippet)
}

/// `---\nkey: value\n---` front matter → (map, rest).
pub fn front_matter(text: &str) -> (HashMap<String, String>, String) {
    let mut m = HashMap::new();
    if let Some(rest) = text.strip_prefix("---\n") {
        if let Some(end) = rest.find("\n---") {
            for l in rest[..end].lines() {
                if let Some((k, v)) = l.split_once(':') {
                    m.insert(k.trim().to_lowercase(), v.trim().trim_matches('"').to_string());
                }
            }
            let body = rest[end + 4..].trim_start_matches(|c| c == '-').to_string();
            return (m, body);
        }
    }
    (m, text.to_string())
}

/// arXiv id (YYMM.NNNNN[vN]) found in a file name.
fn arxiv_id(name: &str) -> Option<String> {
    let b: Vec<char> = name.chars().collect();
    for i in 0..b.len() {
        let d4 = (0..4).all(|j| b.get(i + j).map_or(false, |c| c.is_ascii_digit()));
        if d4 && b.get(i + 4) == Some(&'.') && (i == 0 || !b[i - 1].is_ascii_digit()) {
            let n = b[i + 5..].iter().take_while(|c| c.is_ascii_digit()).count();
            if (4..=5).contains(&n) {
                let mut end = i + 5 + n;
                if b.get(end) == Some(&'v') {
                    let v = b[end + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
                    if v > 0 {
                        end += 1 + v;
                    }
                }
                return Some(b[i..end].iter().collect());
            }
        }
    }
    None
}

pub fn chunks(text: &str) -> Vec<String> {
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut out = vec![];
    let mut i = 0;
    while i < words.len() {
        let (mut j, mut len) = (i, 0);
        while j < words.len() && len + words[j].len() + 1 <= CHUNK_CHARS {
            len += words[j].len() + 1;
            j += 1;
        }
        j = j.max(i + 1);
        out.push(words[i..j].join(" "));
        if j >= words.len() {
            break;
        }
        // step back ≈ OVERLAP_CHARS
        let (mut back, mut k) = (0, j);
        while k > i + 1 && back < OVERLAP_CHARS {
            k -= 1;
            back += words[k].len() + 1;
        }
        i = k;
    }
    out
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if matches!(p.extension().and_then(|e| e.to_str()), Some("md" | "txt" | "pdf")) {
                out.push(p);
            }
        }
    }
}

pub fn import(c: &Connection, dir: &Path, collection: &str, tags: &str) -> Result<String> {
    anyhow::ensure!(dir.is_dir(), "{} is not a directory", dir.display());
    let mut files = vec![];
    walk(dir, &mut files);
    files.sort();
    let (mut docs, mut nchunks, mut failed) = (0, 0, vec![]);
    for f in files {
        let text = if f.extension().map_or(false, |e| e == "pdf") {
            match std::process::Command::new("pdftotext").arg("-q").arg(&f).arg("-").output() {
                Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).to_string(),
                _ => {
                    failed.push(f.display().to_string());
                    continue;
                }
            }
        } else {
            std::fs::read_to_string(&f).unwrap_or_default()
        };
        let (fm, body) = front_matter(&text);
        if body.trim().is_empty() {
            failed.push(f.display().to_string());
            continue;
        }
        let name = f.file_stem().unwrap_or_default().to_string_lossy().to_string();
        let title = fm.get("title").cloned().unwrap_or_else(|| body.lines().map(|l| l.trim().trim_start_matches('#').trim()).find(|l| !l.is_empty()).unwrap_or(&name).chars().take(200).collect());
        let summary: String = fm.get("summary").cloned().unwrap_or_else(|| body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect());
        let path = f.display().to_string();
        // re-import replaces the document
        if let Ok(old) = c.query_row("SELECT id FROM library_docs WHERE path=?", [&path], |r| r.get::<_, i64>(0)) {
            c.execute("DELETE FROM library_chunks WHERE doc_id=?", [old])?;
            c.execute("DELETE FROM library_docs WHERE id=?", [old])?;
        }
        let tg = [fm.get("tags").map(|t| t.trim_matches(|c| c == '[' || c == ']').to_string()), Some(tags.to_string())].into_iter().flatten().filter(|t| !t.is_empty()).collect::<Vec<_>>().join(",");
        c.execute(
            "INSERT INTO library_docs(collection,title,authors,year,url,arxiv_id,path,summary,tags,added_at) VALUES(?,?,?,?,?,?,?,?,?,?)",
            params![collection, title, fm.get("authors"), fm.get("year").and_then(|y| y.parse::<i64>().ok()), fm.get("url"), fm.get("arxiv_id").or(fm.get("arxiv")).cloned().or_else(|| arxiv_id(&name)), path, summary, tg, now()],
        )?;
        let id = c.last_insert_rowid();
        for (i, ch) in chunks(&body).iter().enumerate() {
            c.execute("INSERT INTO library_chunks(doc_id,ord,text) VALUES(?,?,?)", params![id, i as i64, ch])?;
            nchunks += 1;
        }
        docs += 1;
    }
    Ok(format!("imported {docs} documents ({nchunks} chunks) into '{collection}'{}", if failed.is_empty() { String::new() } else { format!("; unreadable: {}", failed.join(", ")) }))
}

/// `<doc>` → metadata + summary; `<doc>:<chunk>` → full chunk text.
pub fn show(c: &Connection, r: &str) -> Result<Value> {
    let (doc, chunk) = match r.split_once(':') {
        Some((d, ch)) => (d.trim_start_matches('L').parse::<i64>()?, Some(ch.parse::<i64>()?)),
        None => (r.trim_start_matches('L').parse::<i64>()?, None),
    };
    let d = crate::db::one_json(c, "SELECT id,collection,title,authors,year,url,arxiv_id,path,summary,tags,(SELECT COUNT(*) FROM library_chunks WHERE doc_id=library_docs.id) chunks FROM library_docs WHERE id=?", [doc])?
        .ok_or_else(|| anyhow::anyhow!("doc {doc} not found"))?;
    Ok(match chunk {
        None => json!({"text": format!("[{doc}] {} ({} chunks)\n{}\n{}", d["title"].as_str().unwrap_or(""), d["chunks"], d["path"].as_str().unwrap_or(""), d["summary"].as_str().unwrap_or("")), "data": d}),
        Some(ch) => {
            let t: String = c.query_row("SELECT text FROM library_chunks WHERE doc_id=? AND ord=?", params![doc, ch], |r| r.get(0)).map_err(|_| anyhow::anyhow!("chunk {doc}:{ch} not found"))?;
            json!({"text": format!("[{doc}:{ch}] {}\n\n{t}", d["title"].as_str().unwrap_or("")), "data": d})
        }
    })
}
