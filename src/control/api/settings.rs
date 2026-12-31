//! `/admin/settings`: the gateway's configuration as one document.
//!
//! For a front that embeds this gateway and keeps the configuration in its own
//! file. Driving the per-object routes from there would mean computing a diff
//! against a database that may have been restored, edited or lost; sending
//! everything and letting the control plane work out the difference in one
//! transaction cannot get out of step.
//!
//! The document owns only what it created (`from_settings`, migration 0061).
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
}

/// A name clients ask for.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsModel {
    name: String,
    #[serde(default)]
    description: String,
    /// Tried in order: the next one is used when the one before it fails.
    targets: Vec<SettingsTarget>,
}

#[derive(Deserialize, Clone, PartialEq)]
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
}

/// A principal a trusted front can name.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SettingsCaller {
    name: String,
    /// Frontend models it may use, exact or ending in `*`.
    #[serde(default)]
    models: Vec<String>,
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

/// Everything wrong with a document that can be seen without the database.
fn validate(doc: &Settings) -> Result<(), ApiError> {
    let providers = unique_names(
        "provider",
        doc.providers
            .iter()
            .map(|p| p.name.as_deref().unwrap_or("")),
    )?;
    let models = unique_names("model", doc.models.iter().map(|m| m.name.as_str()))?;
    unique_names("caller", doc.callers.iter().map(|c| c.name.as_str()))?;

    for p in &doc.providers {
        if p.credential_kind.as_deref() == Some("chatgpt_oauth") {
            return Err(bad(format!(
                "provider {:?}: chatgpt_oauth needs somebody to sign in, so it cannot come from \
                 a document",
                p.name.as_deref().unwrap_or("")
            )));
        }
    }
    let mut seen: BTreeMap<(&str, &str), &SettingsTarget> = BTreeMap::new();
    for m in &doc.models {
        if m.targets.is_empty() {
            return Err(bad(format!("model {:?} has no targets", m.name)));
        }
        let mut own = BTreeSet::new();
        for t in &m.targets {
            let key = (t.provider.as_str(), t.model.as_str());
            if !providers.contains(t.provider.as_str()) {
                return Err(bad(format!(
                    "model {:?} names provider {:?}, which is not in the document",
                    m.name, t.provider
                )));
            }
            if t.model.trim().is_empty() {
                return Err(bad(format!("a target of model {:?} has no model", m.name)));
            }
            if !own.insert(key) {
                return Err(bad(format!("model {:?} has the same target twice", m.name)));
            }
            if [t.input_price_per_mtok, t.output_price_per_mtok]
                .iter()
                .any(|p| p.is_some_and(|p| p < 0))
                || t.default_max_tokens.is_some_and(|n| n <= 0)
            {
                return Err(bad(format!(
                    "a target of model {:?} has a negative price or no room for an answer",
                    m.name
                )));
            }
            // One row carries the price of one model at one provider, so two
            // different prices for it cannot both be stored.
            if *seen.entry(key).or_insert(t) != t {
                return Err(bad(format!(
                    "{}/{} is described in two different ways",
                    t.provider, t.model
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

    let mut backing_ids: BTreeMap<String, Uuid> = BTreeMap::new();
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
        sqlx::query("DELETE FROM frontend_model_defaults WHERE frontend_model_id = $1")
            .bind(frontend)
            .execute(&mut *tx)
            .await
            .map_err(fail)?;

        for (position, t) in (0i32..).zip(&m.targets) {
            let name = format!("{}/{}", t.provider, t.model);
            let backing = match backing_ids.get(&name) {
                Some(id) => *id,
                None => {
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
                    backing_ids.insert(name.clone(), id);
                    id
                }
            };
            sqlx::query(
                "INSERT INTO frontend_model_defaults \
                     (frontend_model_id, provider_model_id, target_model_name, position) \
                 VALUES ($1, $2, $3, $4)",
            )
            .bind(frontend)
            .bind(backing)
            .bind(&name)
            .bind(position)
            .execute(&mut *tx)
            .await
            .map_err(fail)?;
        }
    }

    let mut caller_ids: Vec<Uuid> = Vec::new();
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
        caller_ids.push(caller);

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
        for pattern in &c.models {
            sqlx::query(
                "WITH p AS (INSERT INTO permissions (verb, resource) \
                            VALUES ('model:invoke', $1) \
                            ON CONFLICT (verb, resource) DO UPDATE SET verb = EXCLUDED.verb \
                            RETURNING id) \
                 INSERT INTO role_permissions (role_id, permission_id) SELECT $2, id FROM p \
                 ON CONFLICT DO NOTHING",
            )
            .bind(format!("model/{pattern}"))
            .bind(role)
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

    // What an earlier document made and this one does not name.
    let backing: Vec<Uuid> = backing_ids.into_values().collect();
    let providers: Vec<Uuid> = provider_ids.into_values().collect();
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
    Ok(Json(serde_json::json!({ "digest": digest })))
}
