use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;
use std::path::Path;

use grep_matcher::Matcher;
use grep_regex::RegexMatcherBuilder;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tantivy::collector::{DocSetCollector, TopDocs};
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, Occur, Query, TermQuery, TermSetQuery,
};
use tantivy::schema::{
    Field, IndexRecordOption, Schema, SchemaBuilder, TantivyDocument, TextFieldIndexing,
    TextOptions, Value as _,
};
use tantivy::snippet::SnippetGenerator;
use tantivy::tokenizer::{
    LowerCaser, NgramTokenizer, SimpleTokenizer, TextAnalyzer, Token, TokenFilter, TokenStream,
    Tokenizer,
};
use tantivy::{Index, IndexWriter, Searcher, Term};

use super::bounded_directory::BoundedDirectory;
use super::params::{limit, valid_index_id, valid_text, MAX_FILE_BYTES};
use crate::protocol::ErrorCode;

const TRIGRAM_TOKENIZER: &str = "trigram";
const TRIGRAM_GRAM: usize = 3;
const CODE_TOKENIZER: &str = "code";
const SNIPPET_BYTES: usize = 512;
const PASSAGE_BYTES: usize = 600;
const WRITER_MEMORY_BYTES: usize = 15_000_000;
const MATCHER_SIZE_LIMIT: usize = 10 * 1024 * 1024;
const MATCHER_NEST_LIMIT: u32 = 100;

pub(super) struct IndexedFile {
    pub path: String,
    pub revision: Option<String>,
    pub content: String,
}

struct Fields {
    path: Field,
    revision: Field,
    content: Field,
    terms: Field,
}

pub(super) fn build_index(
    dir: &Path,
    files: &[IndexedFile],
    max_index_bytes: u64,
) -> Result<(), ErrorCode> {
    if max_index_bytes == 0 {
        return Err(ErrorCode::ResourceLimit);
    }
    let directory = BoundedDirectory::open(dir, max_index_bytes)?;
    let guard = directory.clone();
    let (schema, fields) = build_schema();
    let index = Index::open_or_create(directory, schema)
        .map_err(|_| storage_error(&guard))?;
    index.tokenizers().register(
        TRIGRAM_TOKENIZER,
        NgramTokenizer::new(TRIGRAM_GRAM, TRIGRAM_GRAM, false)
            .map_err(|_| ErrorCode::RepositoryError)?,
    );
    index.tokenizers().register(CODE_TOKENIZER, code_tokenizer());
    let mut writer: IndexWriter =
        index
            .writer_with_num_threads(1, WRITER_MEMORY_BYTES)
            .map_err(|_| ErrorCode::ResourceLimit)?;
    writer
        .delete_all_documents()
        .map_err(|_| storage_error(&guard))?;
    for file in files {
        let mut document = TantivyDocument::new();
        document.add_text(fields.path, &file.path);
        if let Some(revision) = &file.revision {
            document.add_text(fields.revision, revision);
        }
        document.add_text(fields.content, &file.content);
        document.add_text(fields.terms, &file.content);
        writer
            .add_document(document)
            .map_err(|_| storage_error(&guard))?;
    }
    writer.commit().map_err(|_| storage_error(&guard))?;
    writer
        .wait_merging_threads()
        .map_err(|_| storage_error(&guard))?;
    if guard.exceeded() {
        return Err(ErrorCode::ResourceLimit);
    }
    Ok(())
}

pub(super) fn search_index(
    dir: &Path,
    params: Value,
    partial: bool,
) -> Result<Value, ErrorCode> {
    let params = SearchParams::parse(params)?;
    let index = open_index(dir)?;
    let fields = fields(&index.schema())?;
    let reader = index.reader().map_err(|_| ErrorCode::IndexIncompatible)?;
    let searcher = reader.searcher();

    let mut matcher_builder = RegexMatcherBuilder::new();
    matcher_builder
        .case_insensitive(!params.case_sensitive)
        .fixed_strings(!params.regex)
        .multi_line(false)
        .dot_matches_new_line(false)
        .line_terminator(Some(b'\n'))
        .size_limit(MATCHER_SIZE_LIMIT)
        .dfa_size_limit(MATCHER_SIZE_LIMIT)
        .nest_limit(MATCHER_NEST_LIMIT);
    let matcher = matcher_builder
        .build(&params.query)
        .map_err(|_| ErrorCode::InvalidParams)?;

    let query = if !params.regex && params.case_sensitive && params.query.chars().count() >= 3 {
        trigram_query(&fields, &params.query)
    } else {
        Box::new(AllQuery) as Box<dyn Query>
    };

    let hits = searcher
        .search(query.as_ref(), &DocSetCollector)
        .map_err(|_| ErrorCode::IndexIncompatible)?;
    let mut documents = Vec::with_capacity(hits.len());
    for address in hits {
        let document: TantivyDocument = searcher
            .doc(address)
            .map_err(|_| ErrorCode::IndexIncompatible)?;
        let path = text(&document, fields.path)?;
        if params
            .path_prefix
            .as_ref()
            .is_some_and(|prefix| !path.starts_with(prefix.as_str()))
        {
            continue;
        }
        let revision = document
            .get_first(fields.revision)
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        documents.push((path, revision, address));
    }
    documents.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.cmp(&right.1))
    });

    let needed = params.max_results + 1;
    let mut found = Vec::new();
    'documents: for (path, revision, address) in documents {
        let document: TantivyDocument = searcher
            .doc(address)
            .map_err(|_| ErrorCode::IndexIncompatible)?;
        let content = text(&document, fields.content)?;
        for (line_number, line) in content.split_inclusive('\n').enumerate() {
            let line = line.strip_suffix('\n').unwrap_or(line);
            let line = line.strip_suffix('\r').unwrap_or(line);
            let Some(hit) = matcher.find(line.as_bytes()).map_err(|_| ErrorCode::InvalidParams)? else {
                continue;
            };
            found.push(SearchItem {
                path: path.clone(),
                revision: revision.clone(),
                line: line_number + 1,
                column: hit.start() + 1,
                snippet: snippet(line, hit.start(), hit.end()),
            });
            if found.len() >= needed { break 'documents; }
        }
    }

    found.sort_by(|left, right| {
        left.path
            .cmp(&right.path)
            .then_with(|| left.revision.cmp(&right.revision))
            .then_with(|| left.line.cmp(&right.line))
            .then_with(|| left.column.cmp(&right.column))
    });
    let truncated = found.len() > params.max_results;
    found.truncate(params.max_results);
    let status = if found.is_empty() { "empty" } else { "ok" };
    let mut result = SearchOutput {
        index_id: params.index_id,
        query: params.query,
        status,
        results: found,
        partial,
        truncated,
    };
    loop {
        let encoded = serde_json::to_vec(&result).map_err(|_| ErrorCode::Internal)?;
        if encoded.len() <= params.max_output_bytes {
            return serde_json::to_value(result).map_err(|_| ErrorCode::Internal);
        }
        if result.results.len() <= 1 {
            return Err(ErrorCode::OutputLimit);
        }
        result.results.pop();
        result.truncated = true;
        result.status = if result.results.is_empty() { "empty" } else { "ok" };
    }
}

pub(super) fn query_index(
    dir: &Path,
    params: Value,
    partial: bool,
) -> Result<Value, ErrorCode> {
    let params = QueryParams::parse(params)?;
    let index = open_index(dir)?;
    let fields = fields(&index.schema())?;
    index.tokenizers().register(CODE_TOKENIZER, code_tokenizer());
    let mut tokenizer = index
        .tokenizers()
        .get(CODE_TOKENIZER)
        .ok_or(ErrorCode::IndexIncompatible)?;
    let reader = index.reader().map_err(|_| ErrorCode::IndexIncompatible)?;
    let searcher = reader.searcher();
    let terms = query_terms(&mut tokenizer, &params.query);
    let paths = params
        .path_prefix
        .as_ref()
        .map(|prefix| prefix_terms(&searcher, fields.path, prefix))
        .transpose()?;
    let mut found = Vec::new();
    let mut truncated = false;
    if !terms.is_empty() && paths.as_ref().is_none_or(|paths| !paths.is_empty()) {
        let matching = terms
            .iter()
            .map(|term| {
                (
                    Occur::Should,
                    Box::new(TermQuery::new(
                        Term::from_field_text(fields.terms, term),
                        IndexRecordOption::WithFreqs,
                    )) as Box<dyn Query>,
                )
            })
            .collect();
        let mut clauses = vec![(
            Occur::Must,
            Box::new(BooleanQuery::new(matching)) as Box<dyn Query>,
        )];
        if let Some(paths) = paths {
            clauses.push((
                Occur::Must,
                Box::new(BoostQuery::new(Box::new(TermSetQuery::new(paths)), 0.0)) as Box<dyn Query>,
            ));
        }
        let query = BooleanQuery::new(clauses);
        let mut generator = SnippetGenerator::create(&searcher, &query, fields.terms)
            .map_err(|_| ErrorCode::IndexIncompatible)?;
        generator.set_max_num_chars(params.max_passage_bytes);
        let hits = searcher
            .search(&query, &TopDocs::with_limit(params.max_results + 1).order_by_score())
            .map_err(|_| ErrorCode::IndexIncompatible)?;
        truncated = hits.len() > params.max_results;
        for (score, address) in hits {
            let document: TantivyDocument = searcher
                .doc(address)
                .map_err(|_| ErrorCode::IndexIncompatible)?;
            let content = text(&document, fields.content)?;
            let snippet = generator.snippet(&content);
            let fragment = snippet.fragment_range();
            let anchor = snippet
                .highlighted()
                .first()
                .map_or(fragment.start, |range| fragment.start + range.start);
            let passage = passage(&content, anchor, fragment.end, params.max_passage_bytes);
            found.push(PassageItem {
                path: text(&document, fields.path)?,
                revision: revision(&document, fields.revision),
                score: (f64::from(score) * 1000.0).round() / 1000.0,
                start_line: passage.start_line,
                end_line: passage.end_line,
                text: passage.text,
            });
        }
        found.sort_by(|left, right| {
            right
                .score
                .total_cmp(&left.score)
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left.revision.cmp(&right.revision))
        });
        found.truncate(params.max_results);
    }
    let status = if found.is_empty() { "empty" } else { "ok" };
    let mut result = QueryOutput {
        index_id: params.index_id,
        query: params.query,
        status,
        passages: found,
        partial,
        truncated,
    };
    loop {
        let encoded = serde_json::to_vec(&result).map_err(|_| ErrorCode::Internal)?;
        if encoded.len() <= params.max_output_bytes {
            return serde_json::to_value(result).map_err(|_| ErrorCode::Internal);
        }
        if result.passages.len() <= 1 {
            return Err(ErrorCode::OutputLimit);
        }
        result.passages.pop();
        result.truncated = true;
        result.status = if result.passages.is_empty() { "empty" } else { "ok" };
    }
}

pub(super) fn read_index(
    dir: &Path,
    params: Value,
    default_revision: Option<&str>,
) -> Result<Value, ErrorCode> {
    let params = ReadParams::parse(params)?;
    let index = open_index(dir)?;
    let fields = fields(&index.schema())?;
    let reader = index.reader().map_err(|_| ErrorCode::IndexIncompatible)?;
    let searcher = reader.searcher();

    let selected = find_document(
        &searcher,
        &fields,
        &params.path,
        params.revision.as_deref(),
        default_revision,
    )?;
    let Some((document, revision)) = selected else {
        return read_output(
            ReadOutput {
                index_id: params.index_id,
                path: params.path,
                revision: params.revision,
                status: "not_found",
                start_line: params.start_line,
                start_column: params.start_column,
                end_line: 0,
                total_lines: 0,
                content: String::new(),
                truncated: false,
                next: None,
            },
            params.max_output_bytes,
        );
    };

    let content = text(&document, fields.content)?;
    let lines = content_lines(&content);
    let total_lines = lines.len();
    let start = params.start_line;
    let end = (start - 1 + params.max_lines).min(total_lines);
    let selected = if let Some(first) = lines.get(start - 1) {
        let offset = params.start_column - 1;
        if offset >= first.len() || !first.is_char_boundary(offset) {
            return Err(ErrorCode::InvalidParams);
        }
        std::iter::once(&first[offset..])
            .chain(lines[start..end].iter().copied())
            .collect::<String>()
    } else if params.start_column == 1 {
        String::new()
    } else {
        return Err(ErrorCode::InvalidParams);
    };
    let next = (end < total_lines).then_some(ReadPosition {
        line: end + 1,
        column: 1,
    });
    let result = ReadOutput {
        index_id: params.index_id,
        path: params.path,
        revision,
        status: "ok",
        start_line: start,
        start_column: params.start_column,
        end_line: if selected.is_empty() { 0 } else { end },
        total_lines,
        content: selected,
        truncated: next.is_some(),
        next,
    };
    read_output(result, params.max_output_bytes)
}

fn read_output(mut page: ReadOutput, max_output_bytes: usize) -> Result<Value, ErrorCode> {
    let encoded_len = serde_json::to_vec(&page)
        .map_err(|_| ErrorCode::Internal)?
        .len();
    if encoded_len <= max_output_bytes {
        return serde_json::to_value(page).map_err(|_| ErrorCode::Internal);
    }
    if page.content.is_empty() {
        return Err(ErrorCode::OutputLimit);
    }
    page.truncated = true;
    page.next = Some(ReadPosition {
        line: page.total_lines,
        column: page.start_column + page.content.len(),
    });
    let start_line = page.start_line;
    let start_column = page.start_column;
    let Value::Object(mut result) = serde_json::to_value(page).map_err(|_| ErrorCode::Internal)?
    else {
        return Err(ErrorCode::Internal);
    };
    crate::http_response::enforce_output_limit(&mut result, "content", max_output_bytes)?;
    let content = result["content"].as_str().ok_or(ErrorCode::Internal)?;
    if content.is_empty() {
        return Err(ErrorCode::OutputLimit);
    }
    let next_line = start_line + content.bytes().filter(|byte| *byte == b'\n').count();
    let next_column = content
        .rsplit_once('\n')
        .map_or(start_column + content.len(), |(_, tail)| tail.len() + 1);
    let end_line = next_line - usize::from(content.ends_with('\n'));
    result.insert("endLine".into(), Value::from(end_line));
    result.insert(
        "next".into(),
        serde_json::to_value(ReadPosition {
            line: next_line,
            column: next_column,
        })
        .map_err(|_| ErrorCode::Internal)?,
    );
    Ok(Value::Object(result))
}

fn storage_error(directory: &BoundedDirectory) -> ErrorCode {
    if directory.exceeded() {
        ErrorCode::ResourceLimit
    } else {
        ErrorCode::RepositoryError
    }
}

fn build_schema() -> (Schema, Fields) {
    let mut builder = SchemaBuilder::new();
    let path = builder.add_text_field("path", tantivy::schema::STRING | tantivy::schema::STORED);
    let revision =
        builder.add_text_field("revision", tantivy::schema::STRING | tantivy::schema::STORED);
    let content = builder.add_text_field(
        "content",
        TextOptions::default()
            .set_stored()
            .set_indexing_options(
                TextFieldIndexing::default()
                    .set_tokenizer(TRIGRAM_TOKENIZER)
                    .set_index_option(IndexRecordOption::Basic)
                    .set_fieldnorms(false),
            ),
    );
    let terms = builder.add_text_field(
        "terms",
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(CODE_TOKENIZER)
                .set_index_option(IndexRecordOption::WithFreqs),
        ),
    );
    (
        builder.build(),
        Fields {
            path,
            revision,
            content,
            terms,
        },
    )
}

fn fields(schema: &Schema) -> Result<Fields, ErrorCode> {
    Ok(Fields {
        path: schema
            .get_field("path")
            .map_err(|_| ErrorCode::IndexIncompatible)?,
        revision: schema
            .get_field("revision")
            .map_err(|_| ErrorCode::IndexIncompatible)?,
        content: schema
            .get_field("content")
            .map_err(|_| ErrorCode::IndexIncompatible)?,
        terms: schema
            .get_field("terms")
            .map_err(|_| ErrorCode::IndexIncompatible)?,
    })
}

fn open_index(dir: &Path) -> Result<Index, ErrorCode> {
    if !dir.is_dir() {
        return Err(ErrorCode::IndexNotFound);
    }
    let index = Index::open_in_dir(dir).map_err(|_| ErrorCode::IndexIncompatible)?;
    if index.schema() != build_schema().0 { return Err(ErrorCode::IndexIncompatible); }
    Ok(index)
}

fn trigram_query(fields: &Fields, query: &str) -> Box<dyn Query> {
    let characters: Vec<char> = query.chars().collect();
    let mut grams = BTreeSet::new();
    for window in characters.windows(TRIGRAM_GRAM) {
        grams.insert(window.iter().collect::<String>());
    }
    if grams.is_empty() {
        return Box::new(AllQuery);
    }
    let clauses = grams
        .into_iter()
        .map(|gram| {
            let term = Term::from_field_text(fields.content, &gram);
            (
                Occur::Must,
                Box::new(TermQuery::new(term, IndexRecordOption::Basic)) as Box<dyn Query>,
            )
        })
        .collect();
    Box::new(BooleanQuery::new(clauses))
}

fn find_document(
    searcher: &Searcher,
    fields: &Fields,
    path: &str,
    revision: Option<&str>,
    default_revision: Option<&str>,
) -> Result<Option<(TantivyDocument, Option<String>)>, ErrorCode> {
    let path_term = Term::from_field_text(fields.path, path);
    let path_query = Box::new(TermQuery::new(path_term, IndexRecordOption::Basic)) as Box<dyn Query>;
    let query: Box<dyn Query> = match revision {
        Some(revision) => Box::new(BooleanQuery::new(vec![
            (Occur::Must, path_query),
            (
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(fields.revision, revision),
                    IndexRecordOption::Basic,
                )) as Box<dyn Query>,
            ),
        ])),
        None => path_query,
    };
    let hits = searcher
        .search(query.as_ref(), &DocSetCollector)
        .map_err(|_| ErrorCode::IndexIncompatible)?;
    let mut candidates = Vec::with_capacity(hits.len());
    for address in hits {
        let document: TantivyDocument = searcher
            .doc(address)
            .map_err(|_| ErrorCode::IndexIncompatible)?;
        let revision = document
            .get_first(fields.revision)
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        candidates.push((revision, address));
    }
    candidates.sort_by(|left, right| left.0.cmp(&right.0));
    let chosen = if revision.is_some() {
        candidates.first()
    } else {
        default_revision
            .and_then(|wanted| {
                candidates
                    .iter()
                    .find(|(candidate, _)| candidate.as_deref() == Some(wanted))
            })
            .or_else(|| candidates.iter().find(|(candidate, _)| candidate.is_none()))
    };
    let Some(entry) = chosen else {
        return Ok(None);
    };
    let revision = entry.0.clone();
    let document: TantivyDocument = searcher
        .doc(entry.1)
        .map_err(|_| ErrorCode::IndexIncompatible)?;
    Ok(Some((document, revision)))
}

fn text(document: &TantivyDocument, field: Field) -> Result<String, ErrorCode> {
    document
        .get_first(field)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
        .ok_or(ErrorCode::IndexIncompatible)
}

fn content_lines(content: &str) -> Vec<&str> {
    if content.is_empty() {
        return Vec::new();
    }
    content.split_inclusive('\n').collect()
}

fn snippet(content: &str, start: usize, end: usize) -> String {
    let start = floor_boundary(content, start);
    let end = end.min(content.len());
    let length = end - start;
    if length >= SNIPPET_BYTES {
        let end = floor_boundary(content, start + SNIPPET_BYTES);
        return content[start..end].to_string();
    }
    let mut low = floor_boundary(content, start.saturating_sub((SNIPPET_BYTES - length) / 2));
    let mut high = floor_boundary(content, (low + SNIPPET_BYTES).min(content.len()));
    if high < end {
        high = end;
        low = floor_boundary(content, high.saturating_sub(SNIPPET_BYTES));
    }
    content[low..high].to_string()
}

fn floor_boundary(content: &str, mut offset: usize) -> usize {
    offset = offset.min(content.len());
    while offset > 0 && !content.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn code_tokenizer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(SplitIdentifiers)
        .filter(LowerCaser)
        .build()
}

#[derive(Clone)]
struct SplitIdentifiers;

impl TokenFilter for SplitIdentifiers {
    type Tokenizer<T: Tokenizer> = SplitIdentifiersFilter<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        SplitIdentifiersFilter {
            tokenizer,
            queue: VecDeque::new(),
            token: Token::default(),
        }
    }
}

#[derive(Clone)]
struct SplitIdentifiersFilter<T> {
    tokenizer: T,
    queue: VecDeque<Token>,
    token: Token,
}

impl<T: Tokenizer> Tokenizer for SplitIdentifiersFilter<T> {
    type TokenStream<'a> = SplitIdentifiersStream<'a, T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        self.queue.clear();
        SplitIdentifiersStream {
            tail: self.tokenizer.token_stream(text),
            queue: &mut self.queue,
            token: &mut self.token,
        }
    }
}

struct SplitIdentifiersStream<'a, T> {
    tail: T,
    queue: &'a mut VecDeque<Token>,
    token: &'a mut Token,
}

impl<T: TokenStream> TokenStream for SplitIdentifiersStream<'_, T> {
    fn advance(&mut self) -> bool {
        if let Some(token) = self.queue.pop_front() {
            *self.token = token;
            return true;
        }
        if !self.tail.advance() {
            return false;
        }
        let token = self.tail.token().clone();
        let parts = identifier_parts(&token.text);
        *self.token = part(&token, parts[0].clone());
        for range in parts[1..].iter().rev() {
            self.queue.push_front(part(&token, range.clone()));
        }
        true
    }

    fn token(&self) -> &Token {
        self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        self.token
    }
}

fn part(token: &Token, range: Range<usize>) -> Token {
    Token {
        offset_from: token.offset_from + range.start,
        offset_to: token.offset_from + range.end,
        text: token.text[range].to_owned(),
        ..token.clone()
    }
}

fn identifier_parts(text: &str) -> Vec<Range<usize>> {
    if !text.chars().any(|c| c.is_uppercase() || c.is_numeric()) {
        return vec![0..text.len()];
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut parts = Vec::new();
    let mut start = 0;
    for index in 1..chars.len() {
        let (offset, character) = chars[index];
        let previous = chars[index - 1].1;
        let next = chars.get(index + 1).map(|(_, character)| *character);
        let boundary = previous.is_lowercase() && character.is_uppercase()
            || previous.is_uppercase()
                && character.is_uppercase()
                && next.is_some_and(|next| next.is_lowercase())
            || previous.is_numeric() != character.is_numeric();
        if boundary {
            parts.push(start..offset);
            start = offset;
        }
    }
    parts.push(start..text.len());
    parts
}

fn revision(document: &TantivyDocument, field: Field) -> Option<String> {
    document
        .get_first(field)
        .and_then(|value| value.as_str())
        .map(str::to_owned)
}

fn query_terms(tokenizer: &mut TextAnalyzer, query: &str) -> BTreeSet<String> {
    let mut stream = tokenizer.token_stream(query);
    let mut terms = BTreeSet::new();
    while stream.advance() {
        terms.insert(stream.token().text.clone());
    }
    terms
}

fn prefix_terms(searcher: &Searcher, field: Field, prefix: &str) -> Result<Vec<Term>, ErrorCode> {
    let mut terms = Vec::new();
    for segment in searcher.segment_readers() {
        let inverted = segment
            .inverted_index(field)
            .map_err(|_| ErrorCode::IndexIncompatible)?;
        let mut stream = inverted
            .terms()
            .range()
            .ge(prefix.as_bytes())
            .into_stream()
            .map_err(|_| ErrorCode::IndexIncompatible)?;
        while let Some((bytes, _)) = stream.next() {
            if !bytes.starts_with(prefix.as_bytes()) {
                break;
            }
            terms.push(Term::from_field_bytes(field, bytes));
        }
    }
    Ok(terms)
}

struct Passage {
    start_line: usize,
    end_line: usize,
    text: String,
}

fn body_len(line: &str) -> usize {
    line.len() - usize::from(line.ends_with('\n'))
}

fn passage(content: &str, anchor: usize, fragment_end: usize, max_bytes: usize) -> Passage {
    let lines = content_lines(content);
    let mut start = 0;
    let mut first = lines.len().saturating_sub(1);
    for (index, line) in lines.iter().enumerate() {
        if anchor < start + line.len() {
            first = index;
            break;
        }
        start += line.len();
    }
    let Some(line) = lines.get(first) else {
        return Passage {
            start_line: 0,
            end_line: 0,
            text: String::new(),
        };
    };
    let end = start + body_len(line);
    if body_len(line) > max_bytes {
        let low = anchor.clamp(start, end);
        let wanted = fragment_end.clamp(low, end);
        let mut high = floor_boundary(content, (low + max_bytes).min(end)).max(low);
        if high < wanted {
            high = floor_boundary(content, wanted);
        }
        let mut text = String::new();
        if low > start {
            text.push_str(&format!("[…{} chars]", low - start));
        }
        text.push_str(&content[low..high]);
        if high < end {
            text.push_str(&format!("[…{} chars]", end - high));
        }
        return Passage {
            start_line: first + 1,
            end_line: first + 1,
            text,
        };
    }
    let mut low = first;
    let mut high = first;
    let mut total = line.len();
    let fits = |index: usize, total: usize| {
        lines
            .get(index)
            .is_some_and(|line| total + line.len() <= max_bytes)
    };
    loop {
        if fits(high + 1, total) {
            total += lines[high + 1].len();
            high += 1;
        } else if low > 0 && fits(low - 1, total) {
            total += lines[low - 1].len();
            low -= 1;
        } else {
            break;
        }
    }
    while low < first && body_len(&lines[low]) == 0 {
        low += 1;
    }
    while high > first && body_len(&lines[high]) == 0 {
        high -= 1;
    }
    let text = lines[low..=high].concat();
    let text = text
        .strip_suffix('\n')
        .map(|text| text.strip_suffix('\r').unwrap_or(text))
        .unwrap_or(&text);
    Passage {
        start_line: low + 1,
        end_line: high + 1,
        text: text.to_owned(),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchItem {
    path: String,
    revision: Option<String>,
    line: usize,
    column: usize,
    snippet: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchOutput {
    index_id: String,
    query: String,
    status: &'static str,
    results: Vec<SearchItem>,
    partial: bool,
    truncated: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PassageItem {
    path: String,
    revision: Option<String>,
    score: f64,
    start_line: usize,
    end_line: usize,
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QueryOutput {
    index_id: String,
    query: String,
    status: &'static str,
    passages: Vec<PassageItem>,
    partial: bool,
    truncated: bool,
}

#[derive(Serialize)]
struct ReadPosition {
    line: usize,
    column: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReadOutput {
    index_id: String,
    path: String,
    revision: Option<String>,
    status: &'static str,
    start_line: usize,
    start_column: usize,
    end_line: usize,
    total_lines: usize,
    content: String,
    truncated: bool,
    next: Option<ReadPosition>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SearchInput {
    index_id: String,
    query: String,
    regex: Option<bool>,
    case_sensitive: Option<bool>,
    path: Option<String>,
    max_results: Option<u64>,
    max_output_bytes: Option<u64>,
}

struct SearchParams {
    index_id: String,
    query: String,
    regex: bool,
    case_sensitive: bool,
    path_prefix: Option<String>,
    max_results: usize,
    max_output_bytes: usize,
}

impl SearchParams {
    fn parse(value: Value) -> Result<Self, ErrorCode> {
        let input: SearchInput =
            serde_json::from_value(value).map_err(|_| ErrorCode::InvalidParams)?;
        if !valid_index_id(&input.index_id) || !valid_text(&input.query, 512) {
            return Err(ErrorCode::InvalidParams);
        }
        Ok(Self {
            index_id: input.index_id,
            query: input.query,
            regex: input.regex.unwrap_or(false),
            case_sensitive: input.case_sensitive.unwrap_or(true),
            path_prefix: path_prefix(input.path)?,
            max_results: limit(input.max_results, 10, 1, 50)? as usize,
            max_output_bytes: limit(input.max_output_bytes, 8192, 1024, 49152)? as usize,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QueryInput {
    index_id: String,
    query: String,
    path: Option<String>,
    max_results: Option<u64>,
    max_passage_bytes: Option<u64>,
    max_output_bytes: Option<u64>,
}

struct QueryParams {
    index_id: String,
    query: String,
    path_prefix: Option<String>,
    max_results: usize,
    max_passage_bytes: usize,
    max_output_bytes: usize,
}

impl QueryParams {
    fn parse(value: Value) -> Result<Self, ErrorCode> {
        let input: QueryInput =
            serde_json::from_value(value).map_err(|_| ErrorCode::InvalidParams)?;
        if !valid_index_id(&input.index_id) || !valid_text(&input.query, 512) {
            return Err(ErrorCode::InvalidParams);
        }
        Ok(Self {
            index_id: input.index_id,
            query: input.query,
            path_prefix: path_prefix(input.path)?,
            max_results: limit(input.max_results, 5, 1, 50)? as usize,
            max_passage_bytes: limit(input.max_passage_bytes, PASSAGE_BYTES as u64, 200, 4000)? as usize,
            max_output_bytes: limit(input.max_output_bytes, 8192, 1024, 49152)? as usize,
        })
    }
}

fn path_prefix(path: Option<String>) -> Result<Option<String>, ErrorCode> {
    match path {
        Some(path) if valid_text(&path, 1024) => Ok(Some(path)),
        Some(_) => Err(ErrorCode::InvalidParams),
        None => Ok(None),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReadInput {
    index_id: String,
    path: String,
    revision: Option<String>,
    start_line: Option<u64>,
    start_column: Option<u64>,
    max_lines: Option<u64>,
    max_output_bytes: Option<u64>,
}

struct ReadParams {
    index_id: String,
    path: String,
    revision: Option<String>,
    start_line: usize,
    start_column: usize,
    max_lines: usize,
    max_output_bytes: usize,
}

impl ReadParams {
    fn parse(value: Value) -> Result<Self, ErrorCode> {
        let input: ReadInput =
            serde_json::from_value(value).map_err(|_| ErrorCode::InvalidParams)?;
        if !valid_index_id(&input.index_id) || !valid_text(&input.path, 1024) {
            return Err(ErrorCode::InvalidParams);
        }
        if let Some(revision) = &input.revision {
            if !(revision.len() == 40 || revision.len() == 64)
                || !revision
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                return Err(ErrorCode::InvalidParams);
            }
        }
        Ok(Self {
            index_id: input.index_id,
            path: input.path,
            revision: input.revision,
            start_line: limit(input.start_line, 1, 1, 10_000_000)? as usize,
            start_column: limit(input.start_column, 1, 1, MAX_FILE_BYTES)? as usize,
            max_lines: limit(input.max_lines, 200, 1, 1000)? as usize,
            max_output_bytes: limit(input.max_output_bytes, 8192, 1024, 49152)? as usize,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use serde_json::json;

    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("pi-web-index-{name}-{}-{nanos}", std::process::id()))
    }

    fn index_id() -> String {
        "0".repeat(64)
    }

    fn file(path: &str, revision: Option<&str>, content: &str) -> IndexedFile {
        IndexedFile {
            path: path.to_string(),
            revision: revision.map(str::to_owned),
            content: content.to_string(),
        }
    }

    fn build(path: &Path, files: &[IndexedFile]) {
        build_index(path, files, 64 * 1024 * 1024).unwrap();
    }

    fn search(path: &Path, value: Value) -> Value {
        search_index(path, value, false).unwrap()
    }

    #[test]
    fn finds_case_sensitive_literal_matches_with_trigram_candidates() {
        let path = temp_dir("literal");
        build(
            &path,
            &[
                file("src/main.rs", None, "fn main() {\n    alpha();\n}\n"),
                file("README.md", None, "Alpha is unrelated\n"),
            ],
        );
        let result = search(
            &path,
            json!({"indexId": index_id(), "query": "alpha"}),
        );
        assert_eq!(result["status"], "ok");
        assert_eq!(result["truncated"], false);
        let results = result["results"].as_array().unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["path"], "src/main.rs");
        assert_eq!(results[0]["revision"], Value::Null);
        assert_eq!(results[0]["line"], 2);
        assert_eq!(results[0]["column"], 5);
        assert!(results[0]["snippet"].as_str().unwrap().contains("alpha"));
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn scans_case_insensitive_and_regex_queries() {
        let path = temp_dir("scan");
        build(&path, &[file("a.txt", None, "Alpha\nbeta\ngamma\n")]);
        let insensitive = search(
            &path,
            json!({"indexId": index_id(), "query": "alpha", "caseSensitive": false}),
        );
        assert_eq!(insensitive["results"][0]["line"], 1);
        let regex = search(
            &path,
            json!({"indexId": index_id(), "query": "b.ta", "regex": true}),
        );
        assert_eq!(regex["results"][0]["line"], 2);
        assert_eq!(regex["results"][0]["column"], 1);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn orders_and_filters_by_path_and_revision() {
        let path = temp_dir("order");
        let a = "a".repeat(40);
        let b = "b".repeat(40);
        build(
            &path,
            &[
                file("z.txt", Some(b.as_str()), "needle\n"),
                file("z.txt", Some(a.as_str()), "needle\n"),
                file("a.txt", None, "needle\ntext\nneedle\n"),
            ],
        );
        let result = search(
            &path,
            json!({"indexId": index_id(), "query": "needle", "maxResults": 2}),
        );
        let results = result["results"].as_array().unwrap();
        assert_eq!(result["truncated"], true);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["path"], "a.txt");
        assert_eq!(results[1]["line"], 3);
        let filtered = search(
            &path,
            json!({"indexId": index_id(), "query": "needle", "path": "z.txt"}),
        );
        let results = filtered["results"].as_array().unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["revision"].as_str(), Some(a.as_str()));
        assert_eq!(results[1]["revision"].as_str(), Some(b.as_str()));
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reads_paged_snapshot_lines() {
        let path = temp_dir("read");
        build(
            &path,
            &[file("src/lib.rs", None, "alpha\nbeta\ngamma\n")],
        );
        let result = read_index(
            &path,
            json!({"indexId": index_id(), "path": "src/lib.rs", "maxLines": 2}),
            None,
        )
        .unwrap();
        assert_eq!(result["status"], "ok");
        assert_eq!(result["startLine"], 1);
        assert_eq!(result["endLine"], 2);
        assert_eq!(result["totalLines"], 3);
        assert_eq!(result["content"], "alpha\nbeta\n");
        assert_eq!(result["truncated"], true);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reads_a_selected_history_revision() {
        let path = temp_dir("revision");
        let old = "a".repeat(40);
        let new = "b".repeat(40);
        build(
            &path,
            &[
                file("f.txt", Some(old.as_str()), "old text\n"),
                file("f.txt", Some(new.as_str()), "new text\n"),
            ],
        );
        let result = read_index(
            &path,
            json!({"indexId": index_id(), "path": "f.txt", "revision": new.clone()}),
            None,
        )
        .unwrap();
        assert_eq!(result["revision"].as_str(), Some(new.as_str()));
        assert_eq!(result["content"], "new text\n");
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn reports_missing_files_and_bad_parameters() {
        let path = temp_dir("missing");
        build(&path, &[file("a.txt", None, "text\n")]);
        let result = read_index(
            &path,
            json!({"indexId": index_id(), "path": "missing.txt"}),
            None,
        )
        .unwrap();
        assert_eq!(result["status"], "not_found");
        assert_eq!(result["totalLines"], 0);
        assert_eq!(result["endLine"], 0);
        assert_eq!(result["content"], "");
        assert!(matches!(
            search_index(
                &path,
                json!({"indexId": index_id(), "query": "[" , "regex": true}),
                false
            ),
            Err(ErrorCode::InvalidParams)
        ));
        assert!(matches!(
            search_index(&temp_dir("absent"), json!({"indexId": index_id(), "query": "x"}), false),
            Err(ErrorCode::IndexNotFound)
        ));
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn rejects_output_that_cannot_hold_one_item() {
        let path = temp_dir("budget");
        let long_path = "a".repeat(1000);
        let query = "b".repeat(500);
        build(&path, &[file(&long_path, None, &query)]);
        assert!(matches!(
            search_index(
                &path,
                json!({"indexId": index_id(), "query": query, "maxOutputBytes": 1024}),
                false
            ),
            Err(ErrorCode::OutputLimit)
        ));
        let _ = std::fs::remove_dir_all(&path);
    }

    fn query(path: &Path, value: Value) -> Value {
        query_index(path, value, false).unwrap()
    }

    #[test]
    fn splits_identifiers_into_lowercased_words() {
        let mut tokenizer = code_tokenizer();
        let terms: Vec<String> = query_terms(
            &mut tokenizer,
            "HTTPServer2 euler_to_rotation XMLHttp.request déjà ???",
        )
        .into_iter()
        .collect();
        assert_eq!(
            terms,
            ["2", "déjà", "euler", "http", "request", "rotation", "server", "to", "xml"]
        );
    }

    #[test]
    fn ranks_passages_by_matched_terms() {
        let path = temp_dir("ranked");
        build(
            &path,
            &[
                file("src/complete.rs", None, "pub fn rotateWalSegment() {\n    todo!()\n}\n"),
                file("src/partial.rs", None, "fn rotate() {}\n"),
                file("docs/none.md", None, "unrelated text\n"),
            ],
        );
        let result = query(
            &path,
            json!({"indexId": index_id(), "query": "wal segment rotate"}),
        );
        assert_eq!(result["status"], "ok");
        assert_eq!(result["truncated"], false);
        assert_eq!(result["partial"], false);
        let passages = result["passages"].as_array().unwrap();
        assert_eq!(passages.len(), 2);
        assert_eq!(passages[0]["path"], "src/complete.rs");
        assert_eq!(passages[0]["revision"], Value::Null);
        assert_eq!(passages[0]["startLine"], 1);
        assert_eq!(passages[0]["endLine"], 3);
        assert_eq!(passages[0]["text"], "pub fn rotateWalSegment() {\n    todo!()\n}");
        assert_eq!(passages[1]["path"], "src/partial.rs");
        assert!(
            passages[0]["score"].as_f64().unwrap() > passages[1]["score"].as_f64().unwrap()
        );
        let filtered = query(
            &path,
            json!({"indexId": index_id(), "query": "wal segment rotate", "path": "docs/"}),
        );
        assert_eq!(filtered["status"], "empty");
        assert_eq!(filtered["passages"].as_array().unwrap().len(), 0);
        let one = query(
            &path,
            json!({"indexId": index_id(), "query": "wal segment rotate", "maxResults": 1}),
        );
        assert_eq!(one["truncated"], true);
        assert_eq!(one["passages"].as_array().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn cuts_a_long_passage_line_and_bounds_the_expansion() {
        let path = temp_dir("passage");
        let long = format!("{} needle {}", "x".repeat(3000), "y".repeat(3000));
        let lines: Vec<String> = (1..=50)
            .map(|i| {
                if i == 25 {
                    format!("needle {}", "z".repeat(92))
                } else {
                    format!("{i:02}{}", "w".repeat(97))
                }
            })
            .collect();
        build(
            &path,
            &[
                file("long.txt", None, &long),
                file("lines.txt", None, &lines.join("\n")),
                file("blank.txt", None, "\n\nneedle\n\n"),
            ],
        );
        let cut = query(
            &path,
            json!({"indexId": index_id(), "query": "needle", "path": "long.txt", "maxPassageBytes": 200}),
        );
        let passage = &cut["passages"][0];
        assert_eq!(passage["startLine"], 1);
        assert_eq!(passage["endLine"], 1);
        let text = passage["text"].as_str().unwrap();
        assert!(text.contains("needle"));
        assert!(text.starts_with("[…") && text.ends_with(" chars]"));
        assert!(text.len() < 300);
        let bounded = query(
            &path,
            json!({"indexId": index_id(), "query": "needle", "path": "lines.txt", "maxPassageBytes": 300}),
        );
        let passage = &bounded["passages"][0];
        assert_eq!(passage["startLine"], 25);
        assert_eq!(passage["endLine"], 27);
        assert_eq!(passage["text"].as_str().unwrap().lines().count(), 3);
        let trimmed = query(
            &path,
            json!({"indexId": index_id(), "query": "needle", "path": "blank.txt"}),
        );
        assert_eq!(trimmed["passages"][0]["startLine"], 3);
        assert_eq!(trimmed["passages"][0]["endLine"], 3);
        assert_eq!(trimmed["passages"][0]["text"], "needle");
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn counts_line_ends_in_the_passage_budget() {
        let path = temp_dir("line-ends");
        build(
            &path,
            &[file("short.txt", None, &format!("needle\n{}", "ab\n".repeat(3000)))],
        );
        let result = query(
            &path,
            json!({"indexId": index_id(), "query": "needle", "maxPassageBytes": 4000, "maxOutputBytes": 49152}),
        );
        let text = result["passages"][0]["text"].as_str().unwrap();
        assert!(text.len() > 3900 && text.len() <= 4000, "{}", text.len());
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn returns_empty_without_words_and_rejects_bad_limits() {
        let path = temp_dir("empty");
        build(&path, &[file("a.txt", None, "text\n")]);
        let empty = query(&path, json!({"indexId": index_id(), "query": "???"}));
        assert_eq!(empty["status"], "empty");
        assert_eq!(empty["passages"].as_array().unwrap().len(), 0);
        let other = temp_dir("budget");
        build(&other, &[file(&"a".repeat(1000), None, "needle\n")]);
        assert!(matches!(
            query_index(
                &other,
                json!({"indexId": index_id(), "query": "needle", "maxOutputBytes": 1024}),
                false
            ),
            Err(ErrorCode::OutputLimit)
        ));
        assert!(matches!(
            query_index(
                &other,
                json!({"indexId": index_id(), "query": "needle", "maxPassageBytes": 100}),
                false
            ),
            Err(ErrorCode::InvalidParams)
        ));
        let _ = std::fs::remove_dir_all(&path);
        let _ = std::fs::remove_dir_all(&other);
    }
}
