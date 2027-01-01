//! `/admin/settings`: the gateway's configuration as one document.
//!
//! For a front that embeds this gateway and keeps the configuration in its own
//! file. Driving the per-object routes from there would mean computing a diff
//! against a database that may have been restored, edited or lost; sending
//! everything and letting the control plane work out the difference in one
//! transaction cannot get out of step.
//!
//! The document owns only what it created (`from_settings`, migrations 0061 and 0062).
//! Anything made by hand stays, and a name already taken by hand is a 409
//! rather than a takeover.
//!
//! Nothing is dialled. `POST /admin/providers` tries a credential before
//! storing it, which is right for a person at a form and wrong here: a front
//! applies this at boot, when the internet may not be up yet.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    /// As `POST /admin/providers` takes them, with a required name.
    #[serde(default)]
    providers: Vec<NewProvider>,
    #[serde(default)]
    models: Vec<SettingsModel>,
    #[serde(default)]
    callers: Vec<SettingsCaller>,
    /// As `POST /admin/prompt-classes` takes them. Rules name them.
    #[serde(default)]
    classes: Vec<NewPromptClass>,
    /// As `POST /admin/mcp-servers` takes them. Callers name them.
    #[serde(default)]
    tool_servers: Vec<NewMcpServer>,
}

/// A name clients ask for.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsModel {
    name: String,
    #[serde(default)]
    description: String,
    /// Who answers when no rule matches. Tried in order: the next one is used
    /// when the one before it fails.
    targets: Vec<SettingsTarget>,
    /// Shares requests out among the targets instead: `weighted`, or the policy
    /// of a pool. The rest of them still stand in for one that fails.
    #[serde(default)]
    balance: Option<String>,
    /// The first one that matches decides.
    #[serde(default)]
    rules: Vec<SettingsRule>,
}

/// One rule of a model.
///
/// `jump` is not here: it shares rules between models that people maintain by
/// hand, and a front that generates the document can repeat them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsRule {
    /// Callers in this document, by name, because their ids are not known to
    /// whoever writes it. Empty means everybody.
    #[serde(default)]
    callers: Vec<String>,
    /// The other conditions, as `POST /admin/frontend-models/{id}/rules` takes
    /// them. Kept raw until the names in it are checked: a misspelt condition
    /// would be dropped, and the rule would match more than was meant.
    #[serde(default)]
    when: serde_json::Map<String, serde_json::Value>,
    /// Empty only for a rule that refuses.
    #[serde(default)]
    targets: Vec<SettingsTarget>,
    #[serde(default)]
    balance: Option<String>,
    #[serde(default)]
    deny: Option<SettingsDeny>,
    #[serde(default)]
    tag: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsDeny {
    #[serde(default = "forbidden")]
    status: i32,
    #[serde(default)]
    message: Option<String>,
}

fn forbidden() -> i32 {
    403
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsTarget {
    /// Name of a provider in this document.
    provider: String,
    /// What that provider calls the model.
    model: String,
    /// Absent keeps the price that is stored, such as one from the price sync:
    /// a front that sends no prices would otherwise undo it with every change,
    /// and budgets in money would stop counting until the next sync.
    #[serde(default)]
    input_price_per_mtok: Option<i64>,
    /// As above.
    #[serde(default)]
    output_price_per_mtok: Option<i64>,
    #[serde(default)]
    default_max_tokens: Option<i32>,
    /// Its share of the requests, relative to the other targets. Only with
    /// `balance: weighted`.
    #[serde(default)]
    weight: Option<i32>,
}

impl SettingsTarget {
    /// The name its row has, and which routing resolves it by.
    fn row(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }

    /// Everything about it that is stored once, however many lists it is in.
    fn stored_once(&self) -> (Option<i64>, Option<i64>, Option<i32>) {
        (
            self.input_price_per_mtok,
            self.output_price_per_mtok,
            self.default_max_tokens,
        )
    }
}

/// A principal a trusted front can name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsCaller {
    name: String,
    /// Frontend models it may use, exact or ending in `*`.
    #[serde(default)]
    models: Vec<String>,
    /// Tool servers it may use, by name, or `*`.
    #[serde(default)]
    tool_servers: Vec<String>,
    #[serde(default)]
    requests_per_min: Option<i32>,
    #[serde(default)]
    tokens_per_min: Option<i32>,
    #[serde(default)]
    budget: Option<PutBudget>,
}

fn bad(message: impl Into<String>) -> ApiError {
    api_error(StatusCode::BAD_REQUEST, message)
}

fn unique_names<'a>(
    what: &str,
    names: impl Iterator<Item = &'a str>,
) -> Result<BTreeSet<&'a str>, ApiError> {
    let mut seen = BTreeSet::new();
    for name in names {
        if name.is_empty() || name.trim() != name {
            return Err(bad(format!("{what} name {name:?} is empty or padded")));
        }
        if !seen.insert(name) {
            return Err(bad(format!("two {what}s are named {name:?}")));
        }
    }
    Ok(seen)
}

/// What is stored for a target, with who described it first.
type Seen<'a> = BTreeMap<String, &'a SettingsTarget>;

fn check_targets<'a>(
    what: &str,
    targets: &'a [SettingsTarget],
    balance: Option<&str>,
    providers: &BTreeSet<&str>,
    seen: &mut Seen<'a>,
) -> Result<(), ApiError> {
    let weighted = match balance {
        None => false,
        Some(b) => pool_policy(b)?.is_none(),
    };
    let mut own = BTreeSet::new();
    for t in targets {
        if !providers.contains(t.provider.as_str()) {
            return Err(bad(format!(
                "{what} names provider {:?}, which is not in the document",
                t.provider
            )));
        }
        if t.model.trim().is_empty() {
            return Err(bad(format!("a target of {what} has no model")));
        }
        if !own.insert(t.row()) {
            return Err(bad(format!("{what} has the same target twice")));
        }
        if t.weight.is_some() && !weighted {
            return Err(bad(format!(
                "{what}: a weight only counts with \"balance\": \"weighted\""
            )));
        }
        if t.weight.is_some_and(|w| w <= 0) {
            return Err(bad(format!("{what}: a weight must be positive")));
        }
        if [t.input_price_per_mtok, t.output_price_per_mtok]
            .iter()
            .any(|p| p.is_some_and(|p| p < 0))
            || t.default_max_tokens.is_some_and(|n| n <= 0)
        {
            return Err(bad(format!(
                "a target of {what} has a negative price or no room for an answer"
            )));
        }
        // One row carries the price of one model at one provider, so two
        // different prices for it cannot both be stored.
        if seen.entry(t.row()).or_insert(t).stored_once() != t.stored_once() {
            return Err(bad(format!(
                "{} is described in two different ways",
                t.row()
            )));
        }
    }
    Ok(())
}

/// The policy of the pool behind a `balance`. `None` is the weighted split.
fn pool_policy(balance: &str) -> Result<Option<String>, ApiError> {
    if balance == "weighted" {
        return Ok(None);
    }
    // An empty one would read as the weighted split.
    if balance.trim().is_empty() {
        return Err(bad(
            "balance is empty; leave it out to try targets in order",
        ));
    }
    validated_policy(Some(balance))
}

/// The conditions of a rule, refusing any that routing does not know.
fn conditions(what: &str, rule: &SettingsRule) -> Result<MatchConditionJson, ApiError> {
    let known = serde_json::to_value(MatchConditionJson::default()).expect("plain data");
    for name in rule.when.keys() {
        if name == "principals" || name == "roles" {
            return Err(bad(format!(
                "{what}: name people in \"callers\", not in {name:?}"
            )));
        }
        if known.get(name).is_none() {
            return Err(bad(format!("{what} has an unknown condition {name:?}")));
        }
    }
    let when: MatchConditionJson =
        serde_json::from_value(serde_json::Value::Object(rule.when.clone()))
            .map_err(|e| bad(format!("{what}: {e}")))?;
    crate::routing::validate_match_json(&when).map_err(|why| bad(format!("{what}: {why}")))?;
    Ok(when)
}

/// Everything wrong with a document that can be seen without the database.
fn validate(doc: &Settings) -> Result<(), ApiError> {
    let providers = unique_names(
        "provider",
        doc.providers
            .iter()
            .map(|p| p.name.as_deref().unwrap_or("")),
    )?;
    let models = unique_names("model", doc.models.iter().map(|m| m.name.as_str()))?;

    for p in &doc.providers {
        if p.credential_kind.as_deref() == Some("chatgpt_oauth") {
            return Err(bad(format!(
                "provider {:?}: chatgpt_oauth needs somebody to sign in, so it cannot come from \
                 a document",
                p.name.as_deref().unwrap_or("")
            )));
        }
    }
    let callers = unique_names("caller", doc.callers.iter().map(|c| c.name.as_str()))?;
    let classes = unique_names("prompt class", doc.classes.iter().map(|c| c.name.as_str()))?;
    let servers = unique_names(
        "tool server",
        doc.tool_servers.iter().map(|t| t.name.as_str()),
    )?;
    for c in &doc.classes {
        validated_class(c)?;
        // A class without examples is published and never matches.
        if c.examples.iter().all(|e| e.trim().is_empty()) {
            return Err(bad(format!("prompt class {:?} has no examples", c.name)));
        }
        if let Some(r) = c.refines.iter().find(|r| !classes.contains(r.as_str())) {
            return Err(bad(format!(
                "prompt class {:?} refines {r:?}, which is not in the document",
                c.name
            )));
        }
    }
    let mut seen = BTreeMap::new();
    for m in &doc.models {
        let what = format!("model {:?}", m.name);
        if m.targets.is_empty() {
            return Err(bad(format!("{what} has no targets")));
        }
        check_targets(
            &what,
            &m.targets,
            m.balance.as_deref(),
            &providers,
            &mut seen,
        )?;
        for (i, r) in m.rules.iter().enumerate() {
            let what = format!("rule {} of model {:?}", i + 1, m.name);
            if r.deny.is_some() != r.targets.is_empty() {
                return Err(bad(format!("{what} needs either targets or a deny")));
            }
            check_targets(
                &what,
                &r.targets,
                r.balance.as_deref(),
                &providers,
                &mut seen,
            )?;
            if let Some(d) = &r.deny {
                if !(400..500).contains(&d.status) {
                    return Err(bad(format!("{what}: a refusal has a 4xx status")));
                }
            }
            if r.tag.as_deref().is_some_and(|t| t.chars().count() > 64) {
                return Err(bad(format!("{what}: a tag has at most 64 characters")));
            }
            if let Some(c) = r.callers.iter().find(|c| !callers.contains(c.as_str())) {
                return Err(bad(format!(
                    "{what} names caller {c:?}, which is not in the document"
                )));
            }
            let when = conditions(&what, r)?;
            if let Some(c) = when.class.filter(|c| !classes.contains(c.as_str())) {
                return Err(bad(format!(
                    "{what} names prompt class {c:?}, which is not in the document"
                )));
            }
        }
    }
    for c in &doc.callers {
        for pattern in &c.models {
            // A grant that matches nothing reads as access given.
            let known = match pattern.strip_suffix('*') {
                Some(stem) => stem.is_empty() || models.iter().any(|m| m.starts_with(stem)),
                None => models.contains(pattern.as_str()),
            };
            if !known {
                return Err(bad(format!(
                    "caller {:?} may use {pattern:?}, but no model in the document matches",
                    c.name
                )));
            }
        }
        if let Some(t) = c
            .tool_servers
            .iter()
            .find(|t| *t != "*" && !servers.contains(t.as_str()))
        {
            return Err(bad(format!(
                "caller {:?} may use tool server {t:?}, which is not in the document",
                c.name
            )));
        }
        if [c.requests_per_min, c.tokens_per_min]
            .iter()
            .any(|v| v.is_some_and(|v| v <= 0))
        {
            return Err(bad(format!(
                "caller {:?}: a limit must be positive",
                c.name
            )));
        }
        if let Some(b) = &c.budget {
            validate_budget(b)?;
        }
    }
    Ok(())
}

/// Turn "the upsert returned no row" into the only reason it can have.
fn owned(id: Option<Uuid>, what: &str, name: &str) -> Result<Uuid, ApiError> {
    id.ok_or_else(|| {
        api_error(
            StatusCode::CONFLICT,
            format!(
                "a {what} named {name:?} already exists and was not made by this document; \
                 rename or delete one of the two"
            ),
        )
    })
}

/// Store one list of targets, behind a pool when requests are shared out.
///
/// `owner` is the table, its column for the owner, and the owner. They are
/// constants of this file, never text from a document.
async fn put_targets(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    owner: (&str, &str, Uuid),
    pool_name: String,
    balance: Option<&str>,
    targets: &[SettingsTarget],
    backing_ids: &BTreeMap<String, Uuid>,
) -> Result<(), ApiError> {
    let fail = |e: sqlx::Error| db_error("applying the settings document", &e);
    let (table, column, id) = owner;
    let Some(balance) = balance.filter(|_| !targets.is_empty()) else {
        for (position, t) in (0i32..).zip(targets) {
            sqlx::query(&format!(
                "INSERT INTO {table} ({column}, provider_model_id, target_model_name, position) \
                 VALUES ($1, $2, $3, $4)"
            ))
            .bind(id)
            .bind(backing_ids[&t.row()])
            .bind(t.row())
            .bind(position)
            .execute(&mut **tx)
            .await
            .map_err(fail)?;
        }
        return Ok(());
    };
    let pool: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO model_pools (name, description, policy, from_settings) \
         VALUES ($1, 'Made by PUT /admin/settings', $2, true) \
         ON CONFLICT (name) DO NOTHING RETURNING id",
    )
    .bind(&pool_name)
    .bind(pool_policy(balance)?)
    .fetch_optional(&mut **tx)
    .await
    .map_err(fail)?;
    let pool = owned(pool, "model pool", &pool_name)?;
    for (position, t) in (0i32..).zip(targets) {
        sqlx::query(
            "INSERT INTO model_pool_members (pool_id, provider_model_id, weight, position) \
             VALUES ($1, $2, $3, $4)",
        )
        .bind(pool)
        .bind(backing_ids[&t.row()])
        .bind(t.weight.unwrap_or_else(default_target_weight))
        .bind(position)
        .execute(&mut **tx)
        .await
        .map_err(fail)?;
    }
    sqlx::query(&format!(
        "INSERT INTO {table} ({column}, model_pool_id, target_model_name, position) \
         VALUES ($1, $2, $3, 0)"
    ))
    .bind(id)
    .bind(pool)
    .bind(&pool_name)
    .execute(&mut **tx)
    .await
    .map_err(fail)?;
    Ok(())
}

/// `GET /admin/settings`: which document is in force. Never the document: it
/// holds credentials, and nothing else here gives one back either.
pub(super) async fn get_settings(
    State(ctx): State<Ctx>,
    _perm: RequireRead,
) -> Result<Json<serde_json::Value>, ApiError> {
    let row: Option<(String, chrono::DateTime<chrono::Utc>)> =
        sqlx::query_as("SELECT digest, applied_at FROM settings_document")
            .fetch_optional(&ctx.pool)
            .await
            .map_err(|e| db_error("reading the settings digest", &e))?;
    let (digest, applied_at) = row.unzip();
    Ok(Json(
        serde_json::json!({ "digest": digest, "applied_at": applied_at }),
    ))
}

/// `PUT /admin/settings`: make the configuration this document, all or nothing.
///
/// A class can be stored here and still never match: this build may have no
/// classifier, or its model did not load. That must not refuse the rest of the
/// configuration, so the answer says it in `warnings`.
///
/// Sending the same one again is not skipped. It puts back anything changed by
/// hand since, which is what a front that finds a difference wants.
pub(super) async fn put_settings(
    State(ctx): State<Ctx>,
    _perm: RequireConfigWrite,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, ApiError> {
    let doc: Settings =
        serde_json::from_slice(&body).map_err(|e| bad(format!("not a settings document: {e}")))?;
    validate(&doc)?;
    let mut described = Vec::with_capacity(doc.providers.len());
    for p in &doc.providers {
        described.push(describe_provider(&ctx, p).await?);
    }
    let mut tools = Vec::with_capacity(doc.tool_servers.len());
    for t in &doc.tool_servers {
        tools.push(describe_mcp_server(&ctx, t)?);
    }
    let digest = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&body));

    let fail = |e: sqlx::Error| db_error("applying the settings document", &e);
    let mut tx = ctx.pool.begin().await.map_err(fail)?;
    // Two documents at once would interleave their deletions.
    sqlx::query("LOCK TABLE settings_document IN EXCLUSIVE MODE")
        .execute(&mut *tx)
        .await
        .map_err(fail)?;

    let mut provider_ids: BTreeMap<&str, Uuid> = BTreeMap::new();
    for (p, d) in doc.providers.iter().zip(&described) {
        let name = p.name.as_deref().unwrap_or("");
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO providers (name, kind, api_base, protocol, auth_header, auth_scheme, \
                 upstream_api_key, credential_kind, catalogue_key, extra_headers, from_settings) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, true) \
             ON CONFLICT (name) DO UPDATE SET kind = EXCLUDED.kind, \
                 api_base = EXCLUDED.api_base, protocol = EXCLUDED.protocol, \
                 auth_header = EXCLUDED.auth_header, auth_scheme = EXCLUDED.auth_scheme, \
                 upstream_api_key = EXCLUDED.upstream_api_key, \
                 credential_kind = EXCLUDED.credential_kind, \
                 catalogue_key = EXCLUDED.catalogue_key, extra_headers = EXCLUDED.extra_headers \
             WHERE providers.from_settings RETURNING id",
        )
        .bind(name)
        .bind(&d.kind)
        .bind(&d.api_base)
        .bind(&d.protocol)
        .bind(&d.auth_header)
        .bind(&d.auth_scheme)
        .bind(&d.encrypted)
        .bind(&d.credential_kind)
        .bind(p.catalogue_key.as_deref().filter(|k| !k.is_empty()))
        .bind(&d.extra_headers)
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?;
        provider_ids.insert(name, owned(id, "provider", name)?);
    }

    // Nothing of these has an identity worth keeping, unlike a caller with its
    // usage, so they are made again. Rules go with their targets below.
    for table in ["model_pools", "mcp_servers", "prompt_classes"] {
        sqlx::query(&format!("DELETE FROM {table} WHERE from_settings"))
            .execute(&mut *tx)
            .await
            .map_err(fail)?;
    }

    let mut backing_ids: BTreeMap<String, Uuid> = BTreeMap::new();
    // Plain loops: borrowing closures do not survive the awaits below.
    let mut all: Vec<&SettingsTarget> = Vec::new();
    for m in &doc.models {
        all.extend(&m.targets);
        for r in &m.rules {
            all.extend(&r.targets);
        }
    }
    for t in all {
        let name = t.row();
        if backing_ids.contains_key(&name) {
            continue;
        }
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO provider_models (name, from_settings) VALUES ($1, true) \
             ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name \
             WHERE provider_models.from_settings RETURNING id",
        )
        .bind(&name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?;
        let id = owned(id, "provider model", &name)?;
        let provider = provider_ids[t.provider.as_str()];
        sqlx::query(
            "DELETE FROM model_backends \
             WHERE provider_model_id = $1 AND provider_id <> $2",
        )
        .bind(id)
        .bind(provider)
        .execute(&mut *tx)
        .await
        .map_err(fail)?;
        sqlx::query(
            "INSERT INTO model_backends (provider_model_id, provider_id, \
                 upstream_model, default_max_tokens, input_price_per_mtok, \
                 output_price_per_mtok) \
             VALUES ($1, $2, $3, $4, $5, $6) \
             ON CONFLICT (provider_model_id, provider_id) DO UPDATE SET \
                 upstream_model = EXCLUDED.upstream_model, \
                 default_max_tokens = EXCLUDED.default_max_tokens, \
                 input_price_per_mtok = COALESCE( \
                     EXCLUDED.input_price_per_mtok, model_backends.input_price_per_mtok), \
                 output_price_per_mtok = COALESCE( \
                     EXCLUDED.output_price_per_mtok, model_backends.output_price_per_mtok)",
        )
        .bind(id)
        .bind(provider)
        .bind(&t.model)
        .bind(t.default_max_tokens)
        .bind(t.input_price_per_mtok)
        .bind(t.output_price_per_mtok)
        .execute(&mut *tx)
        .await
        .map_err(fail)?;
        backing_ids.insert(name, id);
    }

    for c in &doc.classes {
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO prompt_classes (name, description, tier, min_margin, from_settings) \
             VALUES ($1, $2, $3, $4, true) ON CONFLICT (name) DO NOTHING RETURNING id",
        )
        .bind(&c.name)
        .bind(&c.description)
        .bind(validated_class(c)?)
        .bind(c.min_margin)
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?;
        let class = owned(id, "prompt class", &c.name)?;
        for (sql, values) in [
            (
                "INSERT INTO prompt_class_refines (class_id, refines) \
                 SELECT $1, unnest($2::text[]) ON CONFLICT DO NOTHING",
                &c.refines,
            ),
            (
                "INSERT INTO prompt_class_examples (class_id, prompt) \
                 SELECT $1, p FROM unnest($2::text[]) AS p WHERE btrim(p) <> ''",
                &c.examples,
            ),
        ] {
            sqlx::query(sql)
                .bind(class)
                .bind(values)
                .execute(&mut *tx)
                .await
                .map_err(fail)?;
        }
    }

    for (t, d) in doc.tool_servers.iter().zip(&tools) {
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO mcp_servers (name, url, transport, description, auth_header, \
                 auth_scheme, upstream_api_key, enabled, from_settings) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, true) \
             ON CONFLICT (name) DO NOTHING RETURNING id",
        )
        .bind(&t.name)
        .bind(&t.url)
        .bind(&d.transport)
        .bind(&t.description)
        .bind(t.auth_header.as_deref().unwrap_or("authorization"))
        .bind(&d.auth_scheme)
        .bind(&d.encrypted)
        .bind(t.enabled.unwrap_or(true))
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?;
        owned(id, "tool server", &t.name)?;
    }

    let mut frontend_ids: Vec<Uuid> = Vec::new();
    for m in &doc.models {
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO frontend_models (name, description, from_settings) \
             VALUES ($1, $2, true) \
             ON CONFLICT (name) DO UPDATE SET description = EXCLUDED.description \
             WHERE frontend_models.from_settings RETURNING id",
        )
        .bind(&m.name)
        .bind(&m.description)
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?;
        let frontend = owned(id, "frontend model", &m.name)?;
        frontend_ids.push(frontend);
        for table in ["frontend_model_defaults", "routing_rules"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE frontend_model_id = $1"))
                .bind(frontend)
                .execute(&mut *tx)
                .await
                .map_err(fail)?;
        }
        put_targets(
            &mut tx,
            ("frontend_model_defaults", "frontend_model_id", frontend),
            format!("settings:{}", m.name),
            m.balance.as_deref(),
            &m.targets,
            &backing_ids,
        )
        .await?;
    }

    let mut caller_ids: BTreeMap<&str, Uuid> = BTreeMap::new();
    let mut role_ids: Vec<Uuid> = Vec::new();
    for c in &doc.callers {
        // `from_settings` is all that is updated on: a caller switched off by
        // hand comes back on, like every other edit made around the document.
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO principals (name, kind, from_settings) \
             VALUES ($1, 'service_account', true) \
             ON CONFLICT (name) DO UPDATE SET disabled = false \
             WHERE principals.from_settings RETURNING id",
        )
        .bind(&c.name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?;
        let caller = owned(id, "principal", &c.name)?;
        caller_ids.insert(&c.name, caller);

        // Permissions hang on roles, so each caller has one of its own.
        let role_name = format!("settings:{}", c.name);
        let id: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO roles (name, description, from_settings) \
             VALUES ($1, 'Made by PUT /admin/settings', true) \
             ON CONFLICT (name) DO UPDATE SET name = EXCLUDED.name \
             WHERE roles.from_settings RETURNING id",
        )
        .bind(&role_name)
        .fetch_optional(&mut *tx)
        .await
        .map_err(fail)?;
        let role = owned(id, "role", &role_name)?;
        role_ids.push(role);
        for (sql, id) in [
            ("DELETE FROM role_permissions WHERE role_id = $1", role),
            (
                "DELETE FROM principal_roles WHERE principal_id = $1",
                caller,
            ),
        ] {
            sqlx::query(sql)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(fail)?;
        }
        sqlx::query("INSERT INTO principal_roles (principal_id, role_id) VALUES ($1, $2)")
            .bind(caller)
            .bind(role)
            .execute(&mut *tx)
            .await
            .map_err(fail)?;
        let mut grants = Vec::new();
        for m in &c.models {
            grants.push(("model:invoke", format!("model/{m}")));
        }
        for t in &c.tool_servers {
            grants.push(("mcp:invoke", format!("mcp/{t}")));
        }
        for (verb, resource) in grants {
            sqlx::query(
                "WITH p AS (INSERT INTO permissions (verb, resource) \
                            VALUES ($3, $1) \
                            ON CONFLICT (verb, resource) DO UPDATE SET verb = EXCLUDED.verb \
                            RETURNING id) \
                 INSERT INTO role_permissions (role_id, permission_id) SELECT $2, id FROM p \
                 ON CONFLICT DO NOTHING",
            )
            .bind(resource)
            .bind(role)
            .bind(verb)
            .execute(&mut *tx)
            .await
            .map_err(fail)?;
        }

        if c.requests_per_min.is_some() || c.tokens_per_min.is_some() {
            sqlx::query(UPSERT_LIMITS)
                .bind(caller)
                .bind(c.requests_per_min)
                .bind(c.tokens_per_min)
                .execute(&mut *tx)
                .await
                .map_err(fail)?;
        } else {
            sqlx::query("DELETE FROM limits WHERE principal_id = $1")
                .bind(caller)
                .execute(&mut *tx)
                .await
                .map_err(fail)?;
        }
        match &c.budget {
            // Keeps what was already used in this window.
            Some(b) => {
                sqlx::query(UPSERT_BUDGET)
                    .bind(caller)
                    .bind(b.tokens_total)
                    .bind(b.cost_total_micros)
                    .bind(&b.window)
                    .execute(&mut *tx)
                    .await
                    .map_err(fail)?;
            }
            None => {
                sqlx::query("DELETE FROM budgets WHERE principal_id = $1")
                    .bind(caller)
                    .execute(&mut *tx)
                    .await
                    .map_err(fail)?;
            }
        }
    }

    // Last, because a rule names callers.
    for (m, frontend) in doc.models.iter().zip(&frontend_ids) {
        for (position, r) in (0i32..).zip(&m.rules) {
            let what = format!("rule {} of model {:?}", position + 1, m.name);
            let mut when = conditions(&what, r)?;
            when.principals = r.callers.iter().map(|c| caller_ids[c.as_str()]).collect();
            let rule: Uuid = sqlx::query_scalar(
                "INSERT INTO routing_rules (frontend_model_id, position, match_json, action, \
                     deny_status, deny_message, tag) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
            )
            .bind(frontend)
            .bind(position)
            .bind(serde_json::to_value(&when).expect("plain data"))
            .bind(if r.deny.is_some() { "deny" } else { "route" })
            .bind(r.deny.as_ref().map(|d| d.status))
            .bind(r.deny.as_ref().and_then(|d| d.message.as_deref()))
            .bind(r.tag.as_deref().map(str::trim).filter(|t| !t.is_empty()))
            .fetch_one(&mut *tx)
            .await
            .map_err(fail)?;
            put_targets(
                &mut tx,
                ("rule_targets", "rule_id", rule),
                format!("settings:{}#{}", m.name, position + 1),
                r.balance.as_deref(),
                &r.targets,
                &backing_ids,
            )
            .await?;
        }
    }

    // What an earlier document made and this one does not name.
    let backing: Vec<Uuid> = backing_ids.into_values().collect();
    let providers: Vec<Uuid> = provider_ids.into_values().collect();
    let caller_ids: Vec<Uuid> = caller_ids.into_values().collect();
    for (table, keep) in [
        ("frontend_models", &frontend_ids),
        ("provider_models", &backing),
        ("providers", &providers),
        ("principals", &caller_ids),
        ("roles", &role_ids),
    ] {
        sqlx::query(&format!(
            "DELETE FROM {table} WHERE from_settings AND NOT (id = ANY($1))"
        ))
        .bind(keep)
        .execute(&mut *tx)
        .await
        .map_err(fail)?;
    }

    sqlx::query(
        "INSERT INTO settings_document (digest) VALUES ($1) \
         ON CONFLICT (only_row) DO UPDATE SET digest = EXCLUDED.digest, applied_at = now()",
    )
    .bind(&digest)
    .execute(&mut *tx)
    .await
    .map_err(fail)?;
    tx.commit().await.map_err(fail)?;
    refresh(&ctx).await;
    let warnings = if doc.classes.is_empty() || classifies() {
        vec![]
    } else {
        vec!["prompt classes match nothing: this gateway runs without a classifier"]
    };
    Ok(Json(
        serde_json::json!({ "digest": digest, "warnings": warnings }),
    ))
}

/// Whether an example prompt gets a place among the classes here.
fn classifies() -> bool {
    crate::control::build::prompt_class_embedder()
        .is_some_and(|e| e.fast(&["hello".into()]).is_some())
}
