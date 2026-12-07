use crate::{events, PluginState};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Runtime, State};

type PluginStateArc = Arc<Mutex<Option<PluginState>>>;

#[tauri::command]
pub async fn open_database<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    path: String,
    name: String,
    encryption_password: Option<String>,
    collections: Option<Vec<String>>,
) -> Result<(), String> {
    use couchbase_lite::{collection::CollectionChangeListener, Database, DatabaseConfiguration};
    #[cfg(feature = "enterprise")]
    use couchbase_lite::{EncryptionAlgorithm, EncryptionKey};
    use std::path::Path;

    // Acquire the lock before opening so concurrent calls (e.g. React StrictMode
    // double-mount in dev) cannot race on WAL/SHM file initialisation and trigger
    // SQLITE_IOERR_SHMSIZE. All operations below are synchronous (no .await), so
    // holding a std::sync::MutexGuard here is safe.
    let mut guard = state.lock().map_err(|e| e.to_string())?;
    if guard.is_some() {
        return Ok(());
    }

    let dir = Path::new(&path);

    #[cfg(feature = "enterprise")]
    let encryption_key: Option<EncryptionKey> = encryption_password
        .as_deref()
        .filter(|p| !p.is_empty())
        .and_then(|p| EncryptionKey::new_from_password(EncryptionAlgorithm::AES256, p));

    let config = DatabaseConfiguration {
        directory: dir,
        #[cfg(feature = "enterprise")]
        encryption_key,
    };
    let db = Database::open(&name, Some(config)).map_err(|e| e.to_string())?;

    // For each requested collection: ensure it exists and register a change
    // listener so the frontend receives cblite://collection-changed events.
    let mut coll_listeners = vec![];
    let mut kept_collections = vec![];
    for coll_spec in collections.unwrap_or_default() {
        let (scope_name, coll_name) = if let Some((s, c)) = coll_spec.split_once('.') {
            (s.to_string(), c.to_string())
        } else {
            ("_default".to_string(), coll_spec)
        };
        let mut coll = open_collection(&db, &scope_name, &coll_name)?;

        let app_handle = app.clone();
        let listener = coll.add_listener(Box::new(move |_coll, doc_ids| {
            let _ = app_handle.emit(events::COLLECTION_CHANGED, doc_ids);
        }) as CollectionChangeListener);
        coll_listeners.push(listener);
        // The listener dies with the handle it was registered on, so the handle
        // has to outlive it. See PluginState::collections.
        kept_collections.push(coll);
    }

    *guard = Some(PluginState {
        db,
        listeners: vec![],
        coll_listeners,
        collections: kept_collections,
        replicators: std::collections::HashMap::new(),
    });
    Ok(())
}

/// Create (or idempotently ensure) a full-text search index on a collection field.
///
/// - `collection`: e.g. `"_default.knowledge"` or `"knowledge"`
/// - `index_name`: arbitrary name, e.g. `"knowledgeFts"`
/// - `field`:      document field to index, e.g. `"text"`
///
/// Safe to call repeatedly; CBL is a no-op if the identical index already exists.
#[tauri::command]
pub async fn create_fts_index<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    collection: String,
    index_name: String,
    field: String,
    language: Option<String>,
) -> Result<(), String> {
    use couchbase_lite::index::FullTextIndexConfiguration;

    let guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_ref().ok_or("Database not open")?;

    let (scope_name, coll_name) = parse_collection(&collection);
    let coll = open_collection(&plugin_state.db, scope_name, coll_name)?;

    // CBL N1QL FTS expects comma-delimited expressions; the JS API passes space-separated field names.
    let expressions = field.split_whitespace().collect::<Vec<_>>().join(", ");
    let lang = language.as_deref().unwrap_or("en");
    let cfg = FullTextIndexConfiguration::new(
        couchbase_lite::QueryLanguage::N1QL,
        &expressions,
        false,
        Some(lang),
        None,
    )
    .map_err(|e| e.to_string())?;

    coll.create_full_text_index(&index_name, &cfg)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_indexes<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    collection: String,
) -> Result<Vec<String>, String> {
    let guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_ref().ok_or("Database not open")?;
    let (scope_name, coll_name) = parse_collection(&collection);
    let coll = open_collection(&plugin_state.db, scope_name, coll_name)?;
    let names_array = coll.get_index_names().map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    for i in 0..names_array.count() {
        let v = names_array.get(i);
        if let Some(s) = v.as_string() {
            names.push(s.to_string());
        }
    }
    Ok(names)
}

/// Loads the Vector Search extension so vector indexes can be created and
/// queried. Must be called before `open_database` — Couchbase Lite loads
/// the extension once, globally, not per-database, and refuses to create
/// or open a vector index without it. `extension_path` is the directory
/// containing the platform's extension library (e.g.
/// `CouchbaseLiteVectorSearch.so` on Linux), downloaded separately from
/// https://docs.couchbase.com/couchbase-lite/current/c/gs-downloads.html —
/// it is an Enterprise-only, real native library, not something this crate
/// vendors or fetches automatically.
#[cfg(feature = "enterprise")]
#[tauri::command]
pub async fn enable_vector_search(extension_path: String) -> Result<(), String> {
    couchbase_lite::enable_vector_search(&extension_path).map_err(|e| e.to_string())
}

/// Create (or idempotently replace) a vector index on a collection field.
///
/// - `collection`: e.g. `"_default.flow"` or `"flow"`
/// - `index_name`: arbitrary name, e.g. `"vec_idx"`
/// - `expression`: N1QL expression evaluating to the vector array per
///   document, e.g. `"vector"` for a plain top-level field
/// - `dimensions`: length of the vector, e.g. `8`
/// - `centroids`: recommended `sqrt(number of vectors)`; any positive
///   number works for a small demo dataset, just marked "untrained" until
///   enough vectors accumulate
///
/// Not lazy: Couchbase Lite computes the index directly from `expression`
/// on each document, the same way `create_fts_index` does — no
/// `IndexUpdater` step, since the app is expected to write pre-computed
/// vectors as a normal document field rather than raw content CBL would
/// need to embed itself.
#[cfg(feature = "enterprise")]
#[tauri::command]
pub async fn create_vector_index<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    collection: String,
    index_name: String,
    expression: String,
    dimensions: u32,
    centroids: u32,
) -> Result<(), String> {
    use couchbase_lite::VectorIndexConfiguration;

    let guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_ref().ok_or("Database not open")?;

    let (scope_name, coll_name) = parse_collection(&collection);
    let coll = open_collection(&plugin_state.db, scope_name, coll_name)?;

    let config = VectorIndexConfiguration::new(&expression, dimensions, centroids);
    coll.create_vector_index(&index_name, &config)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn close_database<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
) -> Result<(), String> {
    let mut guard = state.lock().map_err(|e| e.to_string())?;
    if let Some(mut plugin_state) = guard.take() {
        drop(plugin_state.listeners);
        for (_, mut replicator) in plugin_state.replicators.drain() {
            replicator.stop(None);
        }
        plugin_state.db.close().map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn get_document<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    collection: String,
    doc_id: String,
) -> Result<Value, String> {
    let guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_ref().ok_or("Database not open")?;

    let (scope_name, coll_name) = parse_collection(&collection);
    let coll = open_collection(&plugin_state.db, scope_name, coll_name)?;

    let doc = coll.get_document(&doc_id).map_err(|e| e.to_string())?;
    let json_str = doc.properties_as_json();
    serde_json::from_str(&json_str).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_document<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    collection: String,
    doc_id: String,
    body: Value,
    encrypted_fields: Option<Vec<String>>,
) -> Result<(), String> {
    use couchbase_lite::Document;

    let mut guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_mut().ok_or("Database not open")?;

    let (scope_name, coll_name) = parse_collection(&collection);
    let mut coll = open_collection(&plugin_state.db, scope_name, coll_name)?;

    // `{ _deleted: true }` or `{ __deleted: true }` are soft-delete sentinels: purge the document.
    // `__deleted` is the preferred non-CBL-reserved tombstone used by JS deleteKnowledgeChunk.
    let is_deleted = body.get("_deleted").and_then(serde_json::Value::as_bool).unwrap_or(false)
        || body.get("__deleted").and_then(serde_json::Value::as_bool).unwrap_or(false);
    if is_deleted {
        // Ignore errors (e.g. NotFound) — if the doc doesn't exist, the desired state is achieved.
        let _ = coll.purge_document_by_id(&doc_id);
        return Ok(());
    }

    let json = serde_json::to_string(&body).map_err(|e| e.to_string())?;
    let mut doc = Document::new_with_id(&doc_id);
    doc.set_properties_as_json(&json)
        .map_err(|e| e.to_string())?;

    // Wrap specified string fields as CBL Encryptable values so the replicator
    // encrypts them before pushing to the server.
    #[cfg(feature = "enterprise")]
    if let Some(fields) = &encrypted_fields {
        use couchbase_lite::encryptable::Encryptable;
        let mut props = doc.mutable_properties();
        for field in fields {
            if let Some(val) = body.get(field).and_then(|v| v.as_str()) {
                let enc = Encryptable::create_with_string(val);
                props.at(field).put_encrypt(&enc);
            }
        }
    }

    coll.save_document(&mut doc).map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn start_replication<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    url: String,
    collection: String,
    direction: String,
    username: Option<String>,
    password: Option<String>,
    session_id: Option<String>,
    cookie_name: Option<String>,
    field_encryption_password: Option<String>,
    field_encryption_salt: Option<String>,
    // Additional collections to replicate in the same replicator.
    // Allows multi-collection sync without multiple replicator instances.
    extra_collections: Option<Vec<String>>,
    // Sync Gateway channel filter applied to EVERY collection in this
    // replicator (primary + extras alike — a real per-collection channel
    // list, not the unimplemented global one; see the comment below).
    //
    // Confirmed live: an empty per-collection channels array is NOT "no
    // filter" — Sync Gateway's BLIP protocol rejects it outright with a
    // fatal `WebSocket error 400, "400 Illegal channel name \"\""`, which
    // kills the WHOLE replicator (push included, not just pull), and does
    // so silently from the caller's perspective unless the `log` crate has
    // a backend registered. This is NOT what the (pre-existing, incorrect)
    // comment two lines below used to claim. Callers MUST pass at least
    // one real channel name the authenticated user actually has access to.
    channels: Option<Vec<String>>,
    // Distinguishes this replicator from any others running on the same
    // database — e.g. `"uplink"` (a server/Edge Server) and `"peer"` (a
    // direct peer-to-peer leg) at once. Defaults to `"default"`, which
    // preserves the original single-replicator behaviour: starting a second
    // replication with the same (or no) label stops and replaces the first,
    // exactly as before.
    label: Option<String>,
    // A server certificate (PEM or DER text) to trust exclusively, e.g. the one a TLS peer
    // listener returned. Anything else is refused.
    pinned_certificate: Option<String>,
    // Accept any self-signed server certificate. Encrypts the link but does NOT authenticate
    // the server; prefer `pinned_certificate`. Ignored when a certificate is pinned.
    accept_self_signed: Option<bool>,
) -> Result<(), String> {
    let label = label.unwrap_or_else(|| "default".to_string());
    use couchbase_lite::{
        Authenticator, Endpoint, MutableArray, ReplicationCollection,
        ReplicationConfigurationContext, Replicator, ReplicatorConfiguration, ReplicatorType,
    };
    use log::{debug, info, error};

    debug!("Starting replication to URL: {}", url);
    debug!("Collection: {}", collection);
    debug!("Direction: {}", direction);
    debug!("Username: {:?}", username);
    debug!("Session ID: {:?}", session_id);
    debug!("Field encryption password: {:?}", field_encryption_password);
    debug!("Field encryption salt: {:?}", field_encryption_salt);
    debug!("Channels: {:?}", channels);

    let channel_names: Vec<String> = channels.unwrap_or_default();
    let make_channels_array = || {
        // No channels means *no filter*, which is not the same as an empty one.
        //
        // MutableArray::new() allocates an empty array; MutableArray::default()
        // is a null pointer. LiteCore treats the first as "filter on this set"
        // and the second as "do not filter at all", and the difference decides
        // whether peer-to-peer replication works:
        //
        //   Sync Gateway  wants a real channel list. An empty array is a fatal
        //                 400 Illegal channel name "" that kills the replicator.
        //   a peer        supports no filtering whatsoever. An empty array is
        //                 still a filter, and the listener answers every pull
        //                 with LiteCore 19 'Filtering not supported'.
        //
        // Always allocating meant a peer replication could never succeed, no
        // matter what the caller passed.
        if channel_names.is_empty() {
            return MutableArray::default();
        }
        let mut arr = MutableArray::new();
        for name in &channel_names {
            arr.append().put_string(name);
        }
        arr
    };

    let mut guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_mut().ok_or("Database not open")?;

    // Restarting under the same label replaces cleanly, exactly like the
    // original single-replicator behaviour — a different label leaves this
    // one alone and simply adds a second, concurrent replicator.
    if let Some(mut existing) = plugin_state.replicators.remove(&label) {
        existing.stop(None);
    }

    let (scope_name, coll_name) = parse_collection(&collection);
    let coll = open_collection(&plugin_state.db, scope_name, coll_name)?;

    let endpoint = Endpoint::new_with_url(&url).map_err(|e| e.to_string())?;
    debug!("Created endpoint for URL: {}", url);

    let repl_type = match direction.as_str() {
        "push" => {
            debug!("Replication direction: push");
            ReplicatorType::Push
        }
        "pull" => {
            debug!("Replication direction: pull");
            ReplicatorType::Pull
        }
        _ => {
            debug!("Replication direction: push and pull");
            ReplicatorType::PushAndPull
        }
    };

// Prefer session auth (SG session cookie) over basic auth
    let authenticator = match session_id.as_deref().filter(|s| !s.is_empty()) {
        Some(sid) => {
            let cookie = cookie_name.as_deref().unwrap_or("SyncGatewaySession");
            debug!("Using session authentication with session ID: {}", sid);
            Some(Authenticator::create_session(sid, cookie))
        }
        _ => match (username.as_deref(), password.as_deref()) {
            (Some(u), Some(p)) if !u.is_empty() => {
                debug!("Using basic authentication with username: {}", u);
                Some(Authenticator::create_password(u, p))
            }
            _ => {
                debug!("No authentication configured");
                None
            }
        },
    };

    // channels: ["*"] requests the SG star channel explicitly, which requires
    // admin_channels:["*"]. Our users only have user.{username}, so ["*"] returns nothing.
    // GLOBAL channels ARE NOT IMPLEMENTED. ONLY PER-COLLECTION channels work
    // (verified in the replicator binding source code at line 771) — and, as
    // of the `channels` parameter above, an empty per-collection array is no
    // longer used: it's a fatal error over BLIP, not "no filter".

    // Build the list of collections to replicate.
    // `collection` is always included; `extra_collections` adds more in one replicator.
    let mut all_specs: Vec<String> = vec![collection.clone()];
    if let Some(extras) = extra_collections {
        for extra in extras {
            if !all_specs.contains(&extra) {
                all_specs.push(extra);
            }
        }
    }

    let mut collections = Vec::new();
    // The primary collection was already resolved above as `coll`; add it first.
    collections.push(ReplicationCollection {
        collection: coll,
        conflict_resolver: None,
        push_filter: None,
        pull_filter: None,
        channels: make_channels_array(),
        document_ids: MutableArray::default(),
    });
    // Add any extra collections.
    for spec in all_specs.iter().skip(1) {
        let (scope_name, coll_name) = parse_collection(spec);
        let extra_coll = open_collection(&plugin_state.db, scope_name, coll_name)?;
        collections.push(ReplicationCollection {
            collection: extra_coll,
            conflict_resolver: None,
            push_filter: None,
            pull_filter: None,
            channels: make_channels_array(),
            document_ids: MutableArray::default(),
        });
    }
    
    // Required for Sync Gateway: accept cookies from parent domain
    let mut headers = std::collections::HashMap::new();
    headers.insert("Accept".to_string(), "application/json".to_string());
    
    // The legacy top-level fields (database, channels, document_ids) are deprecated in
    // favour of per-collection settings, which is what `collections` below uses.
    #[allow(deprecated)]
    let config = ReplicatorConfiguration {
        database: None,
        endpoint,
        replicator_type: repl_type.clone(),
        continuous: true,
        disable_auto_purge: true,
        max_attempts: 5,
        max_attempt_wait_time: 10,
        heartbeat: 30,
        authenticator,
        proxy: None,
        headers,
        pinned_server_certificate: pinned_certificate
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.as_bytes().to_vec()),
        trusted_root_certificates: None,
        channels: MutableArray::default(), // GLOBAL channels ARE NOT IMPLEMENTED! DO NOT USE. Only PER-COLLECTION channels work.
        document_ids: MutableArray::default(),
        collections: Some(collections),
        accept_parent_domain_cookies: true,
        #[cfg(feature = "enterprise")]
        accept_only_self_signed_server_certificate: accept_self_signed.unwrap_or(false),
    };

    debug!("Created replicator configuration with endpoint: {}", url);
    debug!("Replication type: {:?}", repl_type);
    debug!("Collections configured: {} collection(s)", config.collections.as_ref().map_or(0, |c| c.len()));

    let mut context = Box::new(ReplicationConfigurationContext::default());

    // Derive AES-256-GCM field-encryption key from password + base64 salt via PBKDF2-SHA256.
    #[cfg(feature = "enterprise")]
    if let (Some(pass), Some(salt_b64)) = (
        field_encryption_password.as_deref().filter(|s| !s.is_empty()),
        field_encryption_salt.as_deref().filter(|s| !s.is_empty()),
    ) {
        use base64::{Engine, engine::general_purpose};
        use hmac::Hmac;
        use pbkdf2::pbkdf2;
        use sha2::Sha256;

        let salt = general_purpose::STANDARD
            .decode(salt_b64)
            .map_err(|e| format!("invalid salt: {e}"))?;
        let mut key = [0u8; 32];
        pbkdf2::<Hmac<Sha256>>(pass.as_bytes(), &salt, 100_000, &mut key)
            .map_err(|e| format!("pbkdf2 error: {e}"))?;
        context.field_encryption_key = Some(key);
        debug!("Field encryption key derived successfully");
    }

    let app_handle = app.clone();
    let listener_label = label.clone();
    let mut replicator = Replicator::new(config, context)
        .map_err(|e| {
            error!("Failed to create replicator: {}", e);
            e.to_string()
        })?
        .add_change_listener(Box::new(move |status| {
            use couchbase_lite::ReplicatorActivityLevel;
            let activity = match status.activity {
                ReplicatorActivityLevel::Stopped => {
                    info!("Replication '{}' stopped", listener_label);
                    "Stopped"
                }
                ReplicatorActivityLevel::Offline => {
                    info!("Replication '{}' offline", listener_label);
                    "Offline"
                }
                ReplicatorActivityLevel::Connecting => {
                    info!("Replication '{}' connecting", listener_label);
                    "Connecting"
                }
                ReplicatorActivityLevel::Idle => {
                    info!("Replication '{}' idle", listener_label);
                    "Idle"
                }
                ReplicatorActivityLevel::Busy => {
                    info!("Replication '{}' busy", listener_label);
                    "Busy"
                }
            };
            // An object, not a bare string: with more than one replicator
            // running at once the frontend needs to know which one changed.
            // `error` was available on `status.error` all along and simply
            // never read — without it, a fatal handshake failure (wrong
            // credentials, protocol mismatch, unreachable host) reads
            // identically to a normal `Stopped` after a deliberate
            // `stop_replication` call: the frontend sees the activity
            // change and nothing else.
            let error = status.error.as_ref().err().map(|e| e.to_string());
            let _ = app_handle.emit(
                events::REPLICATION_STATUS,
                serde_json::json!({ "replicator": listener_label, "activity": activity, "error": error }),
            );
        }));
    replicator.start(false);
    info!("Replication '{}' started successfully", label);
    plugin_state.replicators.insert(label, replicator);
    Ok(())
}

#[tauri::command]
pub async fn stop_replication<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    label: Option<String>,
) -> Result<(), String> {
    let label = label.unwrap_or_else(|| "default".to_string());
    let mut guard = state.lock().map_err(|e| e.to_string())?;
    if let Some(plugin_state) = guard.as_mut() {
        if let Some(mut replicator) = plugin_state.replicators.remove(&label) {
            replicator.stop(None);
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn execute_query<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    language: String,
    query_str: String,
    parameters: Option<serde_json::Value>,
) -> Result<Vec<serde_json::Value>, String> {
    use couchbase_lite::{FleeceReference, MutableDict, Query, QueryLanguage};

    let guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_ref().ok_or("Database not open")?;

    let lang = if language.eq_ignore_ascii_case("json") {
        QueryLanguage::JSON
    } else {
        QueryLanguage::N1QL
    };

    log::debug!("[execute_query] lang={language} query={query_str:?}");

    let mut query = Query::new(&plugin_state.db, lang, &query_str)
        .map_err(|e| { log::error!("[execute_query] compile error: {e}"); e.to_string() })?;

    if let Some(explain) = query.explain().ok() {
        log::debug!("[execute_query] explain:\n{explain}");
    }

    if let Some(serde_json::Value::Object(map)) = parameters {
        let mut params = MutableDict::new();
        for (key, val) in &map {
            log::debug!("[execute_query] param ${key} = {val}");
            match val {
                serde_json::Value::String(s) => { params.at(key).put_string(s); }
                serde_json::Value::Number(n)  => { params.at(key).put_f64(n.as_f64().unwrap_or(0.0)); }
                serde_json::Value::Bool(b)    => { params.at(key).put_bool(*b); }
                _                             => { params.at(key).put_null(); }
            }
        }
        query.set_parameters(&params);
    }

    let mut result_set = query.execute()
        .map_err(|e| { log::error!("[execute_query] execute error: {e}"); e.to_string() })?;
    let mut rows: Vec<serde_json::Value> = Vec::new();
    while let Some(row) = result_set.next_row() {
        let json_str = row.as_dict().to_json();
        log::debug!("[execute_query] row: {json_str}");
        match serde_json::from_str(&json_str) {
            Ok(v) => rows.push(v),
            Err(e) => log::warn!("[execute_query] failed to parse row JSON: {e} — raw: {json_str}"),
        }
    }
    log::debug!("[execute_query] total rows returned: {}", rows.len());
    Ok(rows)
}

#[tauri::command]
pub async fn save_blob<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    data_b64: String,
    content_type: String,
) -> Result<String, String> {
    use base64::{Engine, engine::general_purpose};

    let data = general_purpose::STANDARD
        .decode(&data_b64)
        .map_err(|e| format!("base64 decode error: {e}"))?;

    let guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_ref().ok_or("Database not open")?;

    let blob_ref = plugin_state
        .db
        .create_blob(&data, &content_type)
        .map_err(|e| e.to_string())?;
    Ok(blob_ref.digest().to_owned())
}

#[tauri::command]
pub async fn get_blob_data<R: Runtime>(
    _app: AppHandle<R>,
    state: State<'_, PluginStateArc>,
    digest: String,
) -> Result<String, String> {
    use base64::{Engine, engine::general_purpose};
    use couchbase_lite::Blob;

    let guard = state.lock().map_err(|e| e.to_string())?;
    let plugin_state = guard.as_ref().ok_or("Database not open")?;

    let blob = Blob::get_from_database(&plugin_state.db, &digest)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Blob not found: {digest}"))?;

    let bytes = blob.load_content().map_err(|e| e.to_string())?;
    Ok(general_purpose::STANDARD.encode(&bytes))
}

/// Shared with the peer module: one spelling of "scope.collection" for the plugin.
pub fn parse_collection_public(s: &str) -> (&str, &str) {
    parse_collection(s)
}

/// Shared with the peer module, for the same reason.
pub fn open_collection_public(
    db: &couchbase_lite::Database,
    scope_name: &str,
    coll_name: &str,
) -> Result<couchbase_lite::collection::Collection, String> {
    open_collection(db, scope_name, coll_name)
}

fn parse_collection(s: &str) -> (&str, &str) {
    if let Some((scope, coll)) = s.split_once('.') {
        (scope, coll)
    } else {
        ("_default", s)
    }
}

/// Return the requested collection.
///
/// CBL 4.1.0 on Linux throws a C++ exception inside
/// `CBLDatabase_CreateCollection` for the built-in default collection
/// (`_default._default`) because the name starts with `_`.
/// Work around this by routing through `CBLDatabase_DefaultCollection`
/// whenever scope == `_default` AND collection == `_default`.
fn open_collection(
    db: &couchbase_lite::Database,
    scope_name: &str,
    coll_name: &str,
) -> Result<couchbase_lite::collection::Collection, String> {
    if scope_name == "_default" && coll_name == "_default" {
        db.default_collection_or_error().map_err(|e| e.to_string())
    } else {
        db.create_collection(coll_name.to_string(), scope_name.to_string())
            .map_err(|e| e.to_string())
    }
}

// ── Predictive model commands ─────────────────────────────────────────────────

/// Tracks names of registered predictive models so they can be unregistered.
pub type PredictionStateArc = Arc<Mutex<std::collections::HashSet<String>>>;

/// ONNX-backed predictive model using tract.
///
/// Input: the dict passed to `PREDICTION()` must contain a key matching
/// `input_field` (default `"input"`) whose value is a JSON array of f32.
/// Output: first output element exposed as `"score"`; full array as `output_field`.
#[cfg(feature = "enterprise")]
struct OnnxModel {
    plan: std::sync::Arc<tract_onnx::prelude::TypedRunnableModel<tract_onnx::prelude::TypedModel>>,
    input_field: String,
    output_field: String,
}

#[cfg(feature = "enterprise")]
impl couchbase_lite::PredictiveModel for OnnxModel {
    fn predict(
        &self,
        input: couchbase_lite::Dict,
    ) -> Option<couchbase_lite::MutableDict> {
        use couchbase_lite::FleeceReference;
        use tract_onnx::prelude::*;

        let json = input.to_json();
        let parsed: serde_json::Value = serde_json::from_str(&json).ok()?;
        let field = parsed.get(&self.input_field)?;

        // Nu/JS lists may be stored as JSON strings in Fleece
        let floats: Vec<f32> = if let Some(arr) = field.as_array() {
            arr.iter().filter_map(|v| v.as_f64().map(|f| f as f32)).collect()
        } else if let Some(s) = field.as_str() {
            let inner: serde_json::Value = serde_json::from_str(s).ok()?;
            inner.as_array()?
                .iter()
                .filter_map(|v| v.as_f64().map(|f| f as f32))
                .collect()
        } else {
            return None;
        };

        if floats.is_empty() {
            return None;
        }

        let len = floats.len();
        let tensor = tract_ndarray::Array2::from_shape_vec((1, len), floats)
            .ok()?
            .into_tensor()
            .into_tvalue();

        let outputs = self.plan.run(tvec![tensor]).ok()?;
        let out = outputs.into_iter().next()?.into_tensor();
        let output_floats: Vec<f64> = out
            .to_array_view::<f32>()
            .ok()?
            .iter()
            .map(|&f| f as f64)
            .collect();

        let mut dict = couchbase_lite::MutableDict::new();
        let json_out = serde_json::to_string(&output_floats).unwrap_or_default();
        dict.at(&self.output_field).put_string(&json_out);
        if let Some(&first) = output_floats.first() {
            dict.at("score").put_f64(first);
        }
        Some(dict)
    }
}

/// Register a predictive model by name.
///
/// Without `onnx_path` registers a stub that always returns `{score: 1.0}`.
/// With `onnx_path` loads the ONNX file via tract and runs real inference.
#[tauri::command]
pub async fn register_predictive_model<R: Runtime>(
    _app: AppHandle<R>,
    pred_state: State<'_, PredictionStateArc>,
    name: String,
    onnx_path: Option<String>,
    input_field: Option<String>,
    output_field: Option<String>,
) -> Result<(), String> {
    #[cfg(feature = "enterprise")]
    {
        use couchbase_lite::{register_predictive_model, MutableDict, PredictiveModel, Dict};

        let input_field  = input_field.unwrap_or_else(|| "input".into());
        let output_field = output_field.unwrap_or_else(|| "output".into());

        match onnx_path {
            Some(path) => {
                use tract_onnx::prelude::*;
                let plan = tract_onnx::onnx()
                    .model_for_path(&path)
                    .map_err(|e| format!("Failed to load ONNX model: {e}"))?
                    .into_optimized()
                    .map_err(|e| format!("Failed to optimise ONNX model: {e}"))?
                    .into_runnable()
                    .map_err(|e| format!("Failed to compile ONNX model: {e}"))?;

                register_predictive_model(&name, OnnxModel {
                    plan: std::sync::Arc::new(plan),
                    input_field,
                    output_field,
                });
            }
            None => {
                struct FixedScoreModel;
                impl PredictiveModel for FixedScoreModel {
                    fn predict(&self, _input: Dict) -> Option<MutableDict> {
                        let mut out = MutableDict::new();
                        out.at("score").put_f64(1.0);
                        Some(out)
                    }
                }
                register_predictive_model(&name, FixedScoreModel);
            }
        }

        pred_state.lock().map_err(|e| e.to_string())?.insert(name);
        return Ok(());
    }

    #[cfg(not(feature = "enterprise"))]
    Err("Predictive queries require the enterprise feature".into())
}

/// Unregister a previously registered predictive model.
#[tauri::command]
pub async fn write_export_file<R: Runtime>(
    _app: AppHandle<R>,
    filename: String,
    data: String,
) -> Result<String, String> {
    // Resolve ~/Downloads, falling back to $HOME
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    let dir = {
        let downloads = std::path::PathBuf::from(&home).join("Downloads");
        if downloads.is_dir() { downloads } else { std::path::PathBuf::from(&home) }
    };
    std::fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    let dest = dir.join(&filename);
    std::fs::write(&dest, data.as_bytes()).map_err(|e| format!("write {}: {e}", dest.display()))?;
    Ok(dest.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn unregister_predictive_model<R: Runtime>(
    _app: AppHandle<R>,
    pred_state: State<'_, PredictionStateArc>,
    name: String,
) -> Result<(), String> {
    #[cfg(feature = "enterprise")]
    {
        couchbase_lite::unregister_predictive_model(&name);
        pred_state.lock().map_err(|e| e.to_string())?.remove(&name);
        return Ok(());
    }

    #[cfg(not(feature = "enterprise"))]
    Err("Predictive queries require the enterprise feature".into())
}
