//! Seiten für Regeln: Liste je Bereich, anlegen, ändern, testen,
//! löschen und erneut anwenden. Nur mit Rolle „Verwalten“ im Bereich.

use std::sync::Arc;

use askama::Template;
use axum::{
    Extension, Form,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
};
use serde::Deserialize;

use crate::{
    app::AppState,
    conflicts::{self, Questions},
    db::DbError,
    eintrag::space_label,
    extract::ExtractError,
    folders::{self, DocType},
    pages::{self, Layout, Section},
    parts, regel_konflikte,
    rules::{self, Check, Draft, FileType, Input, MatchKind, Raw, Rule},
    session::Current,
    spaces::{self, Denied, Role},
};

/// Längster Beispieltext zum Testen.
const MAX_SAMPLE: usize = 20_000;

fn db_error(e: &DbError) -> Response {
    tracing::error!(error = %e, "Regeln: DB-Fehler");
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

fn denied(state: &AppState, current: &Current, d: Denied) -> Response {
    match d {
        Denied::NotFound => pages::error_page(
            state,
            current,
            StatusCode::NOT_FOUND,
            "Nicht gefunden",
            "Diese Regel oder diesen Bereich gibt es nicht, oder du hast keinen Zugriff.",
        ),
        Denied::Forbidden => pages::error_page(
            state,
            current,
            StatusCode::FORBIDDEN,
            "Kein Zugriff",
            "Regeln verwaltet, wer im Bereich die Rolle „Verwalten“ hat.",
        ),
    }
}

/// Zeile der Liste.
#[derive(Debug)]
pub struct RuleRow {
    id: i64,
    name: String,
    enabled: bool,
    /// Angehalten, weil der Ausdruck zu langsam ist.
    too_slow: bool,
    conditions: String,
    actions: String,
}

fn type_name(types: &[DocType], id: Option<i64>) -> Option<String> {
    id.and_then(|i| types.iter().find(|t| t.id == i).map(|t| t.name.clone()))
}

fn summary(r: &Rule, types: &[DocType]) -> RuleRow {
    let d = &r.draft;
    let mut cond = Vec::new();
    if d.match_kind != MatchKind::None {
        cond.push(format!("Inhalt {} „{}“", d.match_kind.label(), d.pattern));
    }
    if let Some(t) = d.file_type {
        cond.push(format!("Typ {}", t.label()));
    }
    if let Some(n) = &d.name_has {
        cond.push(format!("Dateiname enthält „{n}“"));
    }
    if let Some(s) = &d.sender_has {
        cond.push(format!("Absender enthält „{s}“"));
    }
    let mut act = Vec::new();
    if !d.add_tags.is_empty() {
        act.push(format!("Tags: {}", d.add_tags.join(", ")));
    }
    if let Some(t) = type_name(types, d.doc_type) {
        act.push(format!("Dokumentart: {t}"));
    }
    RuleRow {
        id: r.id,
        name: d.name.clone(),
        enabled: d.enabled,
        too_slow: r.slow >= rules::MAX_SLOW,
        conditions: if cond.is_empty() {
            "jede Datei".into()
        } else {
            cond.join(" · ")
        },
        actions: if act.is_empty() {
            "nichts (Dokumentart gelöscht)".into()
        } else {
            act.join(" · ")
        },
    }
}

#[derive(Template)]
#[template(path = "regeln.html")]
struct ListPage {
    layout: Layout,
    csrf: String,
    space_id: i64,
    space_name: String,
    rules: Vec<RuleRow>,
    any_too_slow: bool,
    /// Offene Fragen im Bereich.
    questions: Questions,
    /// Wohin die Antwort zurückführt.
    back: &'static str,
    notice: Option<String>,
}

/// Meldung nach einer Aktion.
#[derive(Debug, Deserialize)]
pub struct Notice {
    ok: Option<String>,
    n: Option<usize>,
}

/// Regeln eines Bereichs.
pub async fn list(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(space): Path<i64>,
    Query(q): Query<Notice>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let res = db
        .call(move |c| {
            let s = match spaces::require(c, uid, space, Role::Manage)? {
                Ok(s) => s,
                Err(d) => return Ok(Err(d)),
            };
            let rules = rules::list(c, uid, space)?.unwrap_or_default();
            Ok(Ok((
                s,
                rules,
                folders::doc_types(c)?,
                conflicts::in_space(c, space)?,
            )))
        })
        .await;
    let (s, list, types, questions) = match res {
        Ok(Ok(v)) => v,
        Ok(Err(d)) => return denied(&state, &current, d),
        Err(e) => return db_error(&e),
    };
    let notice = match q.ok.as_deref() {
        Some("gespeichert") => Some("Regel gespeichert.".to_owned()),
        Some("geloescht") => Some("Regel gelöscht.".to_owned()),
        Some("angewendet") => Some(format!(
            "Regeln werden im Hintergrund auf {} Datei(en) angewendet.",
            q.n.unwrap_or(0)
        )),
        Some(k) => regel_konflikte::notice_text(k).map(str::to_owned),
        None => None,
    };
    pages::render_status(
        &ListPage {
            layout: Layout::new(&state, Some(Section::Bereiche), &current),
            csrf: current.csrf.clone(),
            space_id: s.id,
            space_name: space_label(s.is_private(), &s.name),
            any_too_slow: list
                .iter()
                .any(|r| r.draft.enabled && r.slow >= rules::MAX_SLOW),
            rules: list.iter().map(|r| summary(r, &types)).collect(),
            questions,
            back: "regeln",
            notice,
        },
        StatusCode::OK,
    )
}

/// Werte im Formular (zum erneuten Anzeigen).
#[derive(Debug, Default, Deserialize)]
pub struct RuleForm {
    csrf: String,
    /// `speichern` oder `testen`.
    #[serde(default)]
    action: String,
    #[serde(default)]
    name: String,
    enabled: Option<String>,
    #[serde(default)]
    match_kind: String,
    #[serde(default)]
    pattern: String,
    #[serde(default)]
    file_type: String,
    #[serde(default)]
    name_has: String,
    #[serde(default)]
    sender_has: String,
    #[serde(default)]
    add_tags: String,
    #[serde(default)]
    doc_type: String,
    /// Haken „gilt für jede Datei“, nötig bei einer Regel ohne Bedingung.
    every: Option<String>,
    #[serde(default)]
    sample_text: String,
    #[serde(default)]
    sample_name: String,
    #[serde(default)]
    sample_sender: String,
    #[serde(default)]
    sample_type: String,
}

impl RuleForm {
    fn raw(&self) -> Raw<'_> {
        Raw {
            name: &self.name,
            enabled: self.enabled.is_some(),
            match_kind: &self.match_kind,
            pattern: &self.pattern,
            file_type: &self.file_type,
            name_has: &self.name_has,
            sender_has: &self.sender_has,
            add_tags: &self.add_tags,
            doc_type: &self.doc_type,
        }
    }

    fn from_rule(d: &Draft) -> Self {
        Self {
            name: d.name.clone(),
            enabled: d.enabled.then(|| "ja".into()),
            match_kind: d.match_kind.as_str().into(),
            pattern: d.pattern.clone(),
            file_type: d.file_type.map(|t| t.as_str().into()).unwrap_or_default(),
            name_has: d.name_has.clone().unwrap_or_default(),
            sender_has: d.sender_has.clone().unwrap_or_default(),
            add_tags: d.add_tags.join(", "),
            doc_type: d.doc_type.map(|t| t.to_string()).unwrap_or_default(),
            every: d.is_unconditional().then(|| "ja".into()),
            ..Self::default()
        }
    }

    fn is_type(&self, id: &i64) -> bool {
        self.doc_type == id.to_string()
    }
}

/// Rückmeldung im Formular.
#[derive(Debug, Default)]
struct Feedback {
    error: Option<&'static str>,
    test: Option<TestResult>,
}

/// Ergebnis von „Testen“.
#[derive(Debug)]
pub struct TestResult {
    checks: Vec<Check>,
    hit: bool,
}

#[derive(Template)]
#[template(path = "regel.html")]
struct FormPage {
    layout: Layout,
    csrf: String,
    space_id: i64,
    space_name: String,
    /// `None`: neue Regel.
    id: Option<i64>,
    form: RuleForm,
    kinds: [MatchKind; 5],
    file_types: [FileType; 5],
    types: Vec<DocType>,
    error: Option<&'static str>,
    test: Option<TestResult>,
}

impl FormPage {
    fn action(&self) -> String {
        match self.id {
            Some(id) => format!("/regeln/{id}"),
            None => format!("/bereiche/{}/regeln/neu", self.space_id),
        }
    }
}

async fn show_form(
    state: &AppState,
    current: &Current,
    space: i64,
    id: Option<i64>,
    form: RuleForm,
    fb: Feedback,
    status: StatusCode,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let res = db
        .call(move |c| {
            Ok(match spaces::require(c, uid, space, Role::Manage)? {
                Ok(s) => Ok((s, folders::doc_types(c)?)),
                Err(d) => Err(d),
            })
        })
        .await;
    let (s, types) = match res {
        Ok(Ok(v)) => v,
        Ok(Err(d)) => return denied(state, current, d),
        Err(e) => return db_error(&e),
    };
    pages::render_status(
        &FormPage {
            layout: Layout::new(state, Some(Section::Bereiche), current),
            csrf: current.csrf.clone(),
            space_id: s.id,
            space_name: space_label(s.is_private(), &s.name),
            id,
            form,
            kinds: MatchKind::ALL,
            file_types: FileType::ALL,
            types,
            error: fb.error,
            test: fb.test,
        },
        status,
    )
}

/// Formular: neue Regel.
pub async fn new_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(space): Path<i64>,
) -> Response {
    let form = RuleForm {
        enabled: Some("ja".into()),
        match_kind: MatchKind::None.as_str().into(),
        ..RuleForm::default()
    };
    show_form(
        &state,
        &current,
        space,
        None,
        form,
        Feedback::default(),
        StatusCode::OK,
    )
    .await
}

/// Formular: Regel ändern.
pub async fn edit_page(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    match db.call(move |c| rules::get(c, uid, id)).await {
        Ok(Ok(r)) => {
            show_form(
                &state,
                &current,
                r.space_id,
                Some(id),
                RuleForm::from_rule(&r.draft),
                Feedback::default(),
                StatusCode::OK,
            )
            .await
        }
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}

/// Testet eine Regel am Beispiel; der Fehler ist die Meldung fürs Formular.
async fn run_test(state: &AppState, d: &Draft, f: &RuleForm) -> Result<TestResult, &'static str> {
    // Browser zählen einen Zeilenumbruch als ein Zeichen, schicken aber zwei.
    let text = f.sample_text.replace("\r\n", "\n");
    if text.chars().count() > MAX_SAMPLE {
        return Err("Beispieltext: höchstens 20 000 Zeichen.");
    }
    let input = Input {
        text: (!text.trim().is_empty()).then_some(text.as_str()),
        file_name: (!f.sample_name.trim().is_empty()).then_some(f.sample_name.trim()),
        file_type: FileType::parse(&f.sample_type),
        sender: (!f.sample_sender.trim().is_empty()).then_some(f.sample_sender.trim()),
    };
    match d.test(&state.extractor, &input).await {
        Ok(checks) => {
            let hit = checks.iter().all(|c| c.ok);
            Ok(TestResult { checks, hit })
        }
        Err(ExtractError::Timeout) => {
            Err("Der reguläre Ausdruck braucht zu lange. Bitte einfacher formulieren.")
        }
        Err(e) => {
            tracing::error!(error = %e, "Regeln: Test fehlgeschlagen");
            Err("Der Test ist fehlgeschlagen. Bitte noch einmal versuchen.")
        }
    }
}

/// Speichern oder Testen; `id` `None` legt an.
async fn submit(
    state: &AppState,
    current: &Current,
    space: i64,
    id: Option<i64>,
    form: RuleForm,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    // Vor allem anderen, damit niemand ohne Recht den Hilfsprozess beschäftigt.
    match db
        .call(move |c| spaces::require(c, uid, space, Role::Manage))
        .await
    {
        Ok(Ok(_)) => {}
        Ok(Err(d)) => return denied(state, current, d),
        Err(e) => return db_error(&e),
    }
    let testing = form.action == "testen";
    let mut raw = form.raw();
    if testing {
        // Zum Ausprobieren zählen nur die Bedingungen.
        if raw.name.trim().is_empty() {
            raw.name = "Test";
        }
        if raw.add_tags.trim().is_empty() {
            raw.add_tags = "Test";
        }
    }
    let draft = match Draft::check(&raw) {
        Ok(d) => d,
        Err(i) => {
            return show_form(
                state,
                current,
                space,
                id,
                form,
                Feedback {
                    error: Some(i.message()),
                    test: None,
                },
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await;
        }
    };
    if testing {
        let fb = match run_test(state, &draft, &form).await {
            Ok(t) => Feedback {
                error: None,
                test: Some(t),
            },
            Err(e) => Feedback {
                error: Some(e),
                test: None,
            },
        };
        return show_form(state, current, space, id, form, fb, StatusCode::OK).await;
    }
    if draft.is_unconditional() && form.every.is_none() {
        let fb = Feedback {
            error: Some(
                "Die Regel hat keine Bedingung und träfe auf jede Datei zu. Bitte eine Bedingung eintragen oder „Gilt für jede Datei“ ankreuzen.",
            ),
            test: None,
        };
        let status = StatusCode::UNPROCESSABLE_ENTITY;
        return show_form(state, current, space, id, form, fb, status).await;
    }
    let res = db
        .call(move |c| match id {
            Some(id) => rules::update(c, uid, id, &draft),
            None => rules::create(c, uid, space, &draft),
        })
        .await;
    match res {
        Ok(Ok(Ok(_))) => {
            rules::apply_later(db, state.extractor.clone());
            Redirect::to(&format!("/bereiche/{space}/regeln?ok=gespeichert")).into_response()
        }
        Ok(Ok(Err(i))) => {
            show_form(
                state,
                current,
                space,
                id,
                form,
                Feedback {
                    error: Some(i.message()),
                    test: None,
                },
                StatusCode::UNPROCESSABLE_ENTITY,
            )
            .await
        }
        Ok(Err(d)) => denied(state, current, d),
        Err(e) => db_error(&e),
    }
}

/// Neue Regel speichern oder testen.
pub async fn create(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(space): Path<i64>,
    Form(form): Form<RuleForm>,
) -> Response {
    submit(&state, &current, space, None, form).await
}

/// Regel speichern oder testen.
pub async fn update(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<RuleForm>,
) -> Response {
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    match db.call(move |c| rules::get(c, uid, id)).await {
        Ok(Ok(r)) => submit(&state, &current, r.space_id, Some(id), form).await,
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}

/// Formular mit nur dem CSRF-Wert.
#[derive(Debug, Deserialize)]
pub struct CsrfForm {
    csrf: String,
}

/// Formular „Löschen“ mit Häkchen.
#[derive(Debug, Deserialize)]
pub struct DeleteForm {
    csrf: String,
    confirm: Option<String>,
}

/// Regel löschen.
pub async fn delete(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<DeleteForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    if form.confirm.as_deref() != Some("ja") {
        return pages::error_page(
            &state,
            &current,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Nicht gelöscht",
            "Bitte das Löschen mit dem Häkchen bestätigen.",
        );
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    match db.call(move |c| rules::delete(c, uid, id)).await {
        Ok(Ok(space)) => {
            rules::apply_later(db, state.extractor.clone());
            Redirect::to(&format!("/bereiche/{space}/regeln?ok=geloescht")).into_response()
        }
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}

/// Regeln auf alle Dateien des Bereichs erneut anwenden.
pub async fn reapply(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(space): Path<i64>,
    Form(form): Form<CsrfForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    let waiting = db.clone();
    let res = db
        .call(move |c| {
            let res = rules::reapply_space(c, uid, space)?;
            if res.is_ok() {
                waiting.waiting_parts().retry_space(c, space)?;
            }
            Ok(res)
        })
        .await;
    match res {
        Ok(Ok(n)) => {
            parts::fill_later(db, state.extractor.clone());
            Redirect::to(&format!("/bereiche/{space}/regeln?ok=angewendet&n={n}")).into_response()
        }
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}

/// Regeln auf einen Eintrag erneut anwenden (Eintragsseite, „Schreiben“).
pub async fn reapply_entry(
    State(state): State<Arc<AppState>>,
    Extension(current): Extension<Current>,
    Path(id): Path<i64>,
    Form(form): Form<CsrfForm>,
) -> Response {
    if !current.csrf_ok(&form.csrf) {
        return pages::csrf_failed(&state);
    }
    let Some(db) = state.store.db() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    let uid = current.user.id;
    match db.call(move |c| rules::reapply_entry(c, uid, id)).await {
        Ok(Ok(true)) => {
            // Erst fehlende Anhänge lösen, danach laufen die Regeln.
            db.waiting_parts().retry(id);
            parts::fill_later(db, state.extractor.clone());
            Redirect::to(&format!("/eintrag/{id}?ok=regeln")).into_response()
        }
        Ok(Ok(false)) => pages::error_page(
            &state,
            &current,
            StatusCode::UNPROCESSABLE_ENTITY,
            "Keine Regeln",
            "Regeln gelten nur für Dateien ohne „top secret“.",
        ),
        Ok(Err(d)) => denied(&state, &current, d),
        Err(e) => db_error(&e),
    }
}
