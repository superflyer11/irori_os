//! The Extensions page: every official extension, install and uninstall.

use std::collections::BTreeMap;
use std::time::Duration;

use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::api::{self, CatalogEntry};
use crate::devices::icon;
use crate::settings_form::SettingsForm;

#[component]
pub fn Extensions() -> impl IntoView {
    let catalog = RwSignal::new(Vec::<CatalogEntry>::new());
    let trouble = RwSignal::new(None::<String>);
    let busy = RwSignal::new(None::<String>);
    let search = RwSignal::new(String::new());
    let filter = RwSignal::new("all".to_owned());
    // Which extension's settings form is open, if any — at most one at a time.
    let settings_open = RwSignal::new(None::<String>);
    // `/extensions?settings=echonet` opens that extension's settings once the catalog is in: the
    // "+ Add device" screen's way here when a device isn't found.
    {
        let asked =
            leptos_router::hooks::use_query_map().with_untracked(|query| query.get("settings"));
        let done = StoredValue::new(asked.is_none());
        Effect::new(move |_| {
            if done.get_value() {
                return;
            }
            let Some(asked) = asked.clone() else { return };
            if catalog.with(|entries| {
                entries
                    .iter()
                    .any(|entry| entry.id == asked && entry.config_schema.is_some())
            }) {
                done.set_value(true);
                settings_open.set(Some(asked));
            }
        });
    }
    // And which one's log window, same rule.
    let log_open = RwSignal::new(None::<String>);
    // An extension with full access to the machine doesn't install on the first click. This is
    // the one waiting for that approval.
    let confirm_install = RwSignal::new(None::<String>);
    // Installing an extension by address: first ask for the URL and preview its manifest, then
    // show author, license, source and permissions for confirmation before installing.
    let install_url_open = RwSignal::new(false);
    let install_url_input = RwSignal::new(String::new());
    let install_url_loading = RwSignal::new(false);
    let install_url_error = RwSignal::new(None::<String>);
    let install_url_preview = RwSignal::new(None::<(String, api::ExtensionPreview)>);
    let updating = Updating(RwSignal::new(None::<String>));
    provide_context(updating);
    // Which extension's whole story is open: a card says what fits, and this is the rest.
    let more_open = RwSignal::new(None::<String>);
    // The newest error in each extension's own log, for the mark on its log button.
    let log_errors = RwSignal::new(BTreeMap::<String, String>::new());
    // The trouble somebody has read and cleared, per extension: the mark stays off until that
    // extension's trouble is a different one. Kept by the browser, like other things that are
    // about reading rather than about the home.
    let cleared = RwSignal::new(remembered_cleared());
    Effect::new(move |_| {
        let saved = serde_json::to_string(&cleared.get()).unwrap_or_default();
        crate::devices::remember(CLEARED_KEY, &saved);
    });

    let watch = Watch {
        catalog,
        trouble,
        lost: StoredValue::new(None),
        anyway: RwSignal::new(None),
    };
    let reload = move || {
        spawn_local(async move {
            match api::fetch_catalog().await {
                Ok(entries) => {
                    watch.show(entries);
                    trouble.set(None);
                }
                Err(why) => trouble.set(Some(why)),
            }
        });
    };
    reload();

    // The catalog is read again for as long as the page is open, so an install started
    // anywhere (another tab, before a reload, the CLI, Irori's own update entity) shows here,
    // and its end too. Every second while something is underway, and now and then otherwise.
    // One answer at a time; a failed one is tried again on the next round.
    let asking = StoredValue::new(false);
    let rounds = StoredValue::new(0u32);
    let tick = move || {
        let underway = busy.get_untracked().is_some()
            || catalog.with_untracked(|entries| entries.iter().any(|entry| entry.busy.is_some()));
        rounds.update_value(|n| *n += 1);
        if asking.get_value() || (!underway && rounds.get_value() < IDLE_ROUNDS) {
            return;
        }
        rounds.set_value(0);
        asking.set_value(true);
        spawn_local(async move {
            watch.refresh().await;
            let _ = asking.try_set_value(false);
        });
    };
    let ticking = set_interval_with_handle(tick, SETTLE_POLL).ok();
    on_cleanup(move || {
        if let Some(ticking) = ticking {
            ticking.clear();
        }
    });

    // Looked for when the page opens and whenever what's installed changes — not with every
    // refresh of the catalog, which while something installs is once a second.
    let installed = Memo::new(move |_| {
        catalog.with(|catalog| {
            catalog
                .iter()
                .filter(|entry| entry.installed)
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>()
        })
    });
    Effect::new(move |_| {
        for id in installed.get() {
            spawn_local(async move {
                let Ok(lines) = api::fetch_extension_log(&id).await else {
                    return;
                };
                let newest = crate::log_window::last_error(&lines).map(str::to_owned);
                log_errors.update(|marked| match newest {
                    Some(error) => {
                        marked.insert(id, error);
                    }
                    None => {
                        marked.remove(&id);
                    }
                });
            });
        }
    });

    // The categories actually present, in the order the catalog lists them, so a quick filter
    // never offers a choice that would show nothing.
    let categories = Memo::new(move |_| {
        let mut seen = Vec::new();
        for entry in catalog.get() {
            if !seen.contains(&entry.category) {
                seen.push(entry.category.clone());
            }
        }
        seen
    });

    let visible = Memo::new(move |_| {
        let needle = search.get().to_lowercase();
        let active = filter.get();
        catalog
            .get()
            .into_iter()
            .filter(|entry| {
                (active == "all" || entry.category == active)
                    && (needle.is_empty()
                        || entry.name.to_lowercase().contains(&needle)
                        || entry.description.to_lowercase().contains(&needle))
            })
            .collect::<Vec<_>>()
    });

    view! {
        <div class="page-head">
            <h1>"Extensions"</h1>
            <button
                type="button"
                class="add"
                on:click=move |_| {
                    install_url_input.set(String::new());
                    install_url_error.set(None);
                    install_url_preview.set(None);
                    install_url_open.set(true);
                }
            >
                "Install by address"
            </button>
        </div>
        <p class="lede">
            "Device support and automations are provided by extensions. Official extensions are "
            "in this repository and are not compiled into the core. Install downloads a package, "
            "or builds it in a checkout. Uninstall deletes the package and everything it added. "
            "A build takes a few minutes and continues if you leave this page."
        </p>
        {move || trouble.get().map(|why| {
            // An Uninstall refused because the extension couldn't undo what it changed outside
            // Irori, while that refusal is what's shown: it can be uninstalled anyway.
            let anyway = watch
                .anyway
                .get()
                .filter(|(_, refused)| *refused == why)
                .map(|(id, _)| id);
            view! {
                <p class="banner">
                    {why}
                    {anyway.map(|id| view! {
                        " "
                        <button
                            type="button"
                            class="danger ext-btn"
                            disabled=move || busy.get().is_some()
                            on:click=move |_| act(id.clone(), Do::UninstallAnyway, busy, watch, trouble, false, updating)
                        >
                            "Uninstall anyway"
                        </button>
                    })}
                </p>
            }
        })}

        <div class="ext-controls">
            <input
                class="ext-search"
                type="search"
                placeholder="Search extensions"
                aria-label="Search extensions"
                prop:value=search
                on:input:target=move |ev| search.set(ev.target().value())
            />
            <div class="ext-chips" role="group" aria-label="Filter by category">
                <button
                    type="button"
                    class:active=move || filter.get() == "all"
                    on:click=move |_| filter.set("all".into())
                >
                    "All"
                </button>
                {move || {
                    categories
                        .get()
                        .into_iter()
                        .map(|category| {
                            let label = category_label(&category);
                            let value = category.clone();
                            view! {
                                <button
                                    type="button"
                                    class:active=move || filter.get() == category
                                    on:click=move |_| filter.set(value.clone())
                                >
                                    {label}
                                </button>
                            }
                        })
                        .collect_view()
                }}
            </div>
        </div>

        {move || {
            let entries = visible.get();
            if entries.is_empty() {
                view! { <p class="muted">"No extensions match."</p> }.into_any()
            } else {
                view! {
                    <div class="ext-grid">
                        {
                            entries
                                .into_iter()
                                .map(|entry| {
                                    card(
                                        entry,
                                        busy,
                                        watch,
                                        trouble,
                                        settings_open,
                                        log_open,
                                        confirm_install,
                                        more_open,
                                        log_errors,
                                        cleared,
                                    )
                                })
                                .collect_view()
                        }
                    </div>
                }
                    .into_any()
            }
        }}

        // The open settings form, over the page rather than inside the card that opened it: a
        // form that grows its own card reflows the whole grid around it. Looked up from the
        // catalog by id so the card itself doesn't have to hold it.
        // Read untracked: the catalog is refreshed every second while something installs, and
        // drawing the form again each time would throw away what's being typed into it.
        {move || {
            let id = settings_open.get()?;
            let entry = catalog
                .with_untracked(|entries| entries.iter().find(|entry| entry.id == id).cloned())?;
            let schema = entry.config_schema.clone()?;
            Some(view! {
                <crate::modal::Modal
                    title=format!("{} settings", entry.name)
                    on_close=move || settings_open.set(None)
                >
                    <SettingsForm
                        id=id.clone()
                        schema=schema
                        current=entry.settings.clone()
                        secrets_set=entry.secrets_set.clone()
                        on_close=move || {
                            settings_open.set(None);
                            reload();
                        }
                    />
                </crate::modal::Modal>
            })
        }}

        // Everything a card had no room for: the whole description, what access it has, how it
        // is faring and why, and what it found that Irori can't use yet.
        {move || {
            let id = more_open.get()?;
            let entry = catalog.get().into_iter().find(|entry| entry.id == id)?;
            let unmodeled = unplaced_unmodeled(&id);
            let log_id = id.clone();
            Some(view! {
                <crate::modal::Modal title=entry.name.clone() on_close=move || more_open.set(None)>
                    <div class="ext-more">
                        <p class="muted small">
                            {category_label(&entry.category)}" · "{version_words(&entry)}
                            {entry.state.clone().map(|state| format!(" · {}", state.replace('_', " ")))}
                        </p>
                        <p>{entry.description.clone()}</p>
                        {metadata_rows(entry.author.clone(), entry.license.clone(), entry.source.clone())}
                        {entry.full_access.then(|| view! {
                            <p class="ext-access">
                                "Full access to this machine: it can download and run other "
                                "programs, like a terminal."
                            </p>
                        })}
                        {entry.reason.clone().map(|why| view! {
                            <p class="why">{why}</p>
                            {entry.installed.then(|| view! {
                                <p>
                                    <button
                                        type="button"
                                        class="quiet-button"
                                        on:click=move |_| {
                                            more_open.set(None);
                                            log_open.set(Some(log_id.clone()));
                                        }
                                    >
                                        "View log"
                                    </button>
                                </p>
                            })}
                        })}
                        {unmodeled.map(|text| view! { <p class="muted small">{text}</p> })}
                    </div>
                </crate::modal::Modal>
            })
        }}

        {move || log_open.get().map(|id| {
            let reason = catalog.with(|catalog| {
                catalog
                    .iter()
                    .find(|entry| entry.id == id)
                    .and_then(|entry| entry.reason.clone())
            });
            // Only offered when there is a mark to clear.
            let marked = cleared.with_untracked(|cleared| {
                log_errors.with_untracked(|errors| {
                    troubled(&id, reason.as_deref(), errors, cleared)
                })
            });
            let clear = {
                let id = id.clone();
                Callback::new(move |()| {
                    let (id, reason) = (id.clone(), reason.clone());
                    // What's in the log now, not what was there when the page opened: the
                    // error being cleared is the one just read.
                    spawn_local(async move {
                        let newest = match api::fetch_extension_log(&id).await {
                            Ok(lines) => crate::log_window::last_error(&lines).map(str::to_owned),
                            Err(_) => log_errors.with_untracked(|errors| errors.get(&id).cloned()),
                        };
                        log_errors.update(|errors| match &newest {
                            Some(error) => {
                                errors.insert(id.clone(), error.clone());
                            }
                            None => {
                                errors.remove(&id);
                            }
                        });
                        let seen = trouble_of(reason.as_deref(), newest.as_deref());
                        cleared.update(|cleared| {
                            cleared.insert(id, seen);
                        });
                    });
                })
            };
            if marked {
                view! {
                    <crate::log_window::LogWindow
                        source=crate::log_window::Source::Extension(id)
                        on_close=move || log_open.set(None)
                        on_clear=clear
                    />
                }
                .into_any()
            } else {
                view! {
                    <crate::log_window::LogWindow
                        source=crate::log_window::Source::Extension(id)
                        on_close=move || log_open.set(None)
                    />
                }
                .into_any()
            }
        })}

        // Full access is the one install that has to be asked about (extensions.md §7). The
        // words are the contract's own: "full access to this machine".
        {move || {
            let id = confirm_install.get()?;
            let entry = catalog.get().into_iter().find(|entry| entry.id == id)?;
            let name = entry.name.clone();
            let id_install = id.clone();
            // The same question for a newer version of one that's installed: it's new code
            // being given the same reach.
            let (what, verb) = if entry.installed {
                (Do::Update, "Update")
            } else {
                (Do::Install, "Install")
            };
            Some(view! {
                <crate::modal::Modal
                    title=format!("{verb} {name}?")
                    on_close=move || confirm_install.set(None)
                >
                    <p>
                        {name}
                        " has "
                        <strong>"full access to this machine"</strong>
                        ". It can download and run other programs, the same as a terminal. "
                        {format!("{verb} it only if that is what you want.")}
                    </p>
                    {metadata_rows(entry.author.clone(), entry.license.clone(), entry.source.clone())}
                    <div class="ext-actions">
                        <button
                            type="button"
                            class="danger"
                            on:click=move |_| confirm_install.set(None)
                        >
                            "Cancel"
                        </button>
                        <button
                            type="button"
                            class="add solid"
                            on:click=move |_| {
                                confirm_install.set(None);
                                act(id_install.clone(), what, busy, watch, trouble, true, updating);
                            }
                        >
                            {verb}
                        </button>
                    </div>
                </crate::modal::Modal>
            })
        }}

        // Install an extension by address: fetch its manifest first and show author, license,
        // source (or "not given" when left out) and permissions for confirmation before installing.
        {move || {
            if !install_url_open.get() {
                return None;
            }
            let close = move || {
                if !install_url_loading.get_untracked() {
                    install_url_open.set(false);
                    install_url_error.set(None);
                    install_url_preview.set(None);
                }
            };
            match install_url_preview.get() {
                None => Some(view! {
                    <crate::modal::Modal title="Install by address".to_owned() on_close=close>
                        <form
                            class="ext-url-form"
                            on:submit=move |ev| {
                                ev.prevent_default();
                                if install_url_loading.get_untracked() {
                                    return;
                                }
                                let url = install_url_input.get_untracked().trim().to_owned();
                                if url.is_empty() {
                                    install_url_error.set(Some("Enter an http:// or https:// address.".into()));
                                    return;
                                }
                                install_url_error.set(None);
                                install_url_loading.set(true);
                                spawn_local(async move {
                                    match api::preview_extension_url(&url).await {
                                        Ok(preview) => {
                                            install_url_preview.set(Some((url, preview)));
                                        }
                                        Err(why) => install_url_error.set(Some(why)),
                                    }
                                    install_url_loading.set(false);
                                });
                            }
                        >
                            <p class="muted small">
                                "Enter the http:// or https:// address of an extension archive (.tar.gz). "
                                "Irori reads its manifest and asks you to confirm before installing it."
                            </p>
                            <input
                                class="ext-search"
                                type="url"
                                placeholder="https://example.com/extension.tar.gz"
                                aria-label="Extension archive address"
                                disabled=move || install_url_loading.get()
                                prop:value=install_url_input
                                on:input:target=move |ev| install_url_input.set(ev.target().value())
                            />
                            {move || install_url_error.get().map(|why| view! {
                                <p class="banner">{why}</p>
                            })}
                            <div class="ext-actions">
                                <button
                                    type="button"
                                    class="danger"
                                    disabled=move || install_url_loading.get()
                                    on:click=move |_| close()
                                >
                                    "Cancel"
                                </button>
                                <button
                                    type="submit"
                                    class="add solid"
                                    disabled=move || install_url_loading.get()
                                >
                                    {move || if install_url_loading.get() { "Checking…" } else { "Continue" }}
                                </button>
                            </div>
                        </form>
                    </crate::modal::Modal>
                }.into_any()),
                Some((url, preview)) => {
                    let name = preview.name.clone();
                    let id = preview.id.clone();
                    let full_access = preview.full_access;
                    let network = preview.network.clone();
                    Some(view! {
                        <crate::modal::Modal
                            title=format!("Install {name}?")
                            on_close=close
                        >
                            <div class="ext-more">
                                <p class="muted small">
                                    {format!("{} · {}", preview.id, preview.version)}
                                </p>
                                {preview.description.clone().map(|desc| view! { <p>{desc}</p> })}
                                {metadata_rows(
                                    preview.author.clone(),
                                    preview.license.clone(),
                                    preview.source.clone(),
                                )}
                                <p class="muted small">
                                    "Author, license and source are as given by the extension and are not verified."
                                </p>
                                {(!network.is_empty()).then(|| view! {
                                    <p class="muted small">
                                        {format!("Uses the internet: connects to {}", network.join(", "))}
                                    </p>
                                })}
                                {full_access.then(|| view! {
                                    <p class="ext-access">
                                        {name.clone()}
                                        " has "
                                        <strong>"full access to this machine"</strong>
                                        ". It can download and run other programs, the same as a terminal. "
                                        "Install it only if that is what you want."
                                    </p>
                                })}
                                {move || install_url_error.get().map(|why| view! {
                                    <p class="banner">{why}</p>
                                })}
                                <div class="ext-actions">
                                    <button
                                        type="button"
                                        class="quiet-button"
                                        disabled=move || install_url_loading.get()
                                        on:click=move |_| {
                                            install_url_error.set(None);
                                            install_url_preview.set(None);
                                        }
                                    >
                                        "Back"
                                    </button>
                                    <button
                                        type="button"
                                        class="danger"
                                        disabled=move || install_url_loading.get()
                                        on:click=move |_| close()
                                    >
                                        "Cancel"
                                    </button>
                                    <button
                                        type="button"
                                        class="add solid"
                                        disabled=move || install_url_loading.get()
                                        on:click=move |_| {
                                            if install_url_loading.get_untracked() {
                                                return;
                                            }
                                            let url = url.clone();
                                            let id = id.clone();
                                            install_url_error.set(None);
                                            install_url_loading.set(true);
                                            spawn_local(async move {
                                                match api::install_extension_url(&url, full_access).await {
                                                    Ok(()) => {
                                                        install_url_open.set(false);
                                                        install_url_preview.set(None);
                                                        trouble.set(None);
                                                        watch.refresh().await;
                                                        settle(&id, watch.catalog).await;
                                                    }
                                                    Err(refused) => {
                                                        install_url_error.set(Some(refused.error));
                                                    }
                                                }
                                                install_url_loading.set(false);
                                            });
                                        }
                                    >
                                        {move || if install_url_loading.get() { "Installing…" } else { "Install" }}
                                    </button>
                                </div>
                            </div>
                        </crate::modal::Modal>
                    }.into_any())
                }
            }
        }}
    }
}

/// One extension: what it is in a couple of lines, and its buttons. Every card is the same
/// height whatever its extension has to say; the rest is behind "Show more". What's wrong with
/// one isn't written on its card — the mark on its log button says there is something to read.
#[allow(clippy::too_many_arguments)]
fn card(
    entry: CatalogEntry,
    busy: RwSignal<Option<String>>,
    watch: Watch,
    trouble: RwSignal<Option<String>>,
    settings_open: RwSignal<Option<String>>,
    log_open: RwSignal<Option<String>>,
    confirm_install: RwSignal<Option<String>>,
    more_open: RwSignal<Option<String>>,
    log_errors: RwSignal<BTreeMap<String, String>>,
    cleared: RwSignal<BTreeMap<String, String>>,
) -> impl IntoView {
    let id = entry.id.clone();
    let id_busy = id.clone();
    let id_click = id.clone();
    let id_gear = id.clone();
    let id_log = id.clone();
    let id_more = id.clone();
    let id_update = id.clone();
    let id_marked = id.clone();
    let installed = entry.installed;
    let full_access = entry.full_access;
    let running = entry.state.as_deref() == Some("running");
    // Nothing is wrong with it — it just hasn't been told something it can't start without, and
    // the way out is the very button next to this.
    let needs_setup = entry.state.as_deref() == Some("needs_setup");
    // Waiting for its program to dial in is not a failure. The reason is what it's waiting
    // for, shown as ordinary text, and it doesn't mark the log button.
    let waiting = entry.state.as_deref() == Some("waiting");
    let waiting_for = if waiting { entry.reason.clone() } else { None };
    let schema = entry.config_schema.clone();
    // Irori's own word that something went wrong, or an error in what the extension wrote —
    // unless that very trouble has been read and cleared.
    let reason = if waiting { None } else { entry.reason.clone() };
    let troubled = move || {
        log_errors.with(|errors| {
            cleared.with(|cleared| troubled(&id_marked, reason.as_deref(), errors, cleared))
        })
    };
    // What's being done to it: what the server says is underway, whoever asked, and otherwise
    // what this page asked for and the server hasn't said yet. The server's word comes first: a
    // click refused because another tab is updating it is shown as that update.
    // A `Memo` rather than a plain closure: it's `Copy`, so the same check can be read from each
    // button's `disabled`, its progress bar, and its label.
    let updating = expect_context::<Updating>();
    let underway = entry.busy.as_deref().and_then(Do::from_busy);
    let work = Memo::new(move |_| {
        if underway.is_some() || busy.get().as_deref() != Some(id_busy.as_str()) {
            underway
        } else if updating.0.get().as_deref() == Some(id_busy.as_str()) {
            Some(Do::Update)
        } else if installed {
            Some(Do::Uninstall)
        } else {
            Some(Do::Install)
        }
    });
    let is_busy = Memo::new(move |_| work.get().is_some());
    let doing = move |what| work.get() == Some(what);

    view! {
        <section class="ext-card">
            <span class="ext-category">{category_label(&entry.category)}</span>
            <div class="ext-card-head">
                // `entry.icon` is whether the icon endpoint has bytes to serve, which for an
                // official extension it does before Install: the binary carries each one's icon.
                {icon(&entry.id, entry.icon)}
                <div class="ext-card-title">
                    <span class="name">{entry.name.clone()}</span>
                    <span class="muted small">{version_words(&entry)}</span>
                </div>
            </div>
            <div class="ext-standing">
                {entry.state.clone().map(|state| view! {
                    <span class="state" class:ok=running class:wants-setup=needs_setup>
                        {state.replace('_', " ")}
                    </span>
                })}
                {waiting_for.map(|why| view! { <span class="muted small">{why}</span> })}
                {full_access.then(|| view! { <span class="chip quiet ext-full">"full access"</span> })}
                {(!entry.network.is_empty()).then(|| view! {
                    <span class="chip quiet" title=format!("Connects to {}", entry.network.join(", "))>
                        "uses the internet"
                    </span>
                })}
            </div>
            <p class="muted ext-description">{entry.description.clone()}</p>
            <p class="muted small ext-byline">
                {byline_text(entry.author.as_deref(), entry.license.as_deref())}
            </p>
            <button
                type="button"
                class="quiet-button ext-more-button"
                on:click=move |_| more_open.set(Some(id_more.clone()))
            >
                "Show more"
            </button>
            <div class="ext-actions">
                {if installed {
                    view! {
                        <button
                            type="button"
                            class="danger ext-btn"
                            disabled=move || is_busy.get()
                            on:click=move |_| act(id_click.clone(), Do::Uninstall, busy, watch, trouble, false, updating)
                        >
                            {move || doing(Do::Uninstall).then(|| view! { <span class="bar" aria-hidden="true"></span> })}
                            <span class="label">
                                {move || if doing(Do::Uninstall) { "Uninstalling…" } else { "Uninstall" }}
                            </span>
                        </button>
                    }
                        .into_any()
                } else {
                    view! {
                        <button
                            type="button"
                            class="add ext-btn"
                            disabled=move || is_busy.get()
                            on:click=move |_| {
                                if full_access {
                                    confirm_install.set(Some(id.clone()));
                                } else {
                                    act(id.clone(), Do::Install, busy, watch, trouble, false, updating);
                                }
                            }
                        >
                            {move || doing(Do::Install).then(|| view! { <span class="bar" aria-hidden="true"></span> })}
                            <span class="label">
                                {move || if doing(Do::Install) { "Installing…" } else { "Install" }}
                            </span>
                        </button>
                    }
                        .into_any()
                }}
                {outdated(&entry).then(|| {
                    let id = id_update.clone();
                    view! {
                        <button
                            type="button"
                            class="add ext-btn"
                            disabled=move || is_busy.get()
                            title="Replaces this version with the newer one. Its devices, settings and data are kept."
                            on:click=move |_| {
                                if full_access {
                                    confirm_install.set(Some(id.clone()));
                                } else {
                                    act(id.clone(), Do::Update, busy, watch, trouble, false, updating);
                                }
                            }
                        >
                            {move || doing(Do::Update).then(|| view! { <span class="bar" aria-hidden="true"></span> })}
                            <span class="label">
                                {move || if doing(Do::Update) { "Updating…" } else { "Update" }}
                            </span>
                        </button>
                    }
                })}
                {(installed && schema.is_some()).then(|| {
                    // An extension that can't start until someone fills a setting in says so
                    // in words: a gear next to "needs setup" is a puzzle, not an instruction.
                    view! {
                        <button
                            type="button"
                            class="ext-settings-btn"
                            class:wants-setup=needs_setup
                            aria-label=if needs_setup { "Set it up" } else { "Settings" }
                            title=if needs_setup { "Set it up" } else { "Settings" }
                            on:click=move |_| settings_open.set(Some(id_gear.clone()))
                        >
                            {if needs_setup {
                                "Set it up".into_any()
                            } else {
                                crate::icons::icon(crate::icons::Icon::Gear)
                            }}
                        </button>
                    }
                })}
                // The same button on every installed extension, in the same place, whether or
                // not anything is wrong. When something is, it carries a mark.
                {installed.then(|| {
                    let label = troubled.clone();
                    let title = troubled.clone();
                    let marked = troubled.clone();
                    view! {
                        <button
                            type="button"
                            class="ext-settings-btn ext-log-btn"
                            class:troubled=troubled
                            aria-label=move || if label() { "Log (contains errors)" } else { "Log" }
                            title=move || {
                                if title() {
                                    "An error occurred: open this extension's log"
                                } else {
                                    "This extension's log"
                                }
                            }
                            on:click=move |_| log_open.set(Some(id_log.clone()))
                        >
                            {crate::icons::icon(crate::icons::Icon::Logs)}
                            <span class="ext-mark" aria-hidden="true" hidden=move || !marked()>"!"</span>
                        </button>
                    }
                })}
            </div>
        </section>
    }
}

/// Where the browser keeps which troubles have been cleared.
const CLEARED_KEY: &str = "irori.extensions.cleared";

fn remembered_cleared() -> BTreeMap<String, String> {
    crate::devices::stored(CLEARED_KEY)
        .and_then(|saved| serde_json::from_str(&saved).ok())
        .unwrap_or_default()
}

/// An extension's trouble, as one thing that can be told apart from its next trouble: why Irori
/// says it failed, and the newest error in its log.
fn trouble_of(reason: Option<&str>, newest_error: Option<&str>) -> String {
    format!(
        "{}\n{}",
        reason.unwrap_or_default(),
        newest_error.unwrap_or_default()
    )
}

/// Whether an extension's log button carries the mark: it has trouble, and it isn't the trouble
/// somebody already cleared.
fn troubled(
    id: &str,
    reason: Option<&str>,
    errors: &BTreeMap<String, String>,
    cleared: &BTreeMap<String, String>,
) -> bool {
    let newest = errors.get(id).map(String::as_str);
    if reason.is_none() && newest.is_none() {
        return false;
    }
    cleared.get(id).map(String::as_str) != Some(trouble_of(reason, newest).as_str())
}

fn category_label(category: &str) -> String {
    match category {
        "protocol" => "Protocol".into(),
        "demo" => "Demo".into(),
        "automation" => "Automation".into(),
        other => other.into(),
    }
}

/// How often to re-check the catalog while an install is underway or still settling.
const SETTLE_POLL: Duration = Duration::from_secs(1);
/// And otherwise, in rounds of `SETTLE_POLL`: often enough that an install started in another
/// tab shows here within a few seconds.
const IDLE_ROUNDS: u32 = 5;
/// How long to keep polling before giving up and clearing the busy state regardless — long
/// enough for a real first-time provisioning step (Zigbee downloads Node.js and installs
/// Zigbee2MQTT the first time it runs), not so long that a genuinely stuck extension spins the
/// button forever. Its own state badge keeps showing what's going on either way.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The extension being updated, if one is: its card says "Updating…", not "Uninstalling…".
#[derive(Debug, Clone, Copy)]
struct Updating(RwSignal<Option<String>>);

/// What a card's button asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Do {
    Install,
    /// Replace the installed version with the catalog's, keeping everything else.
    Update,
    Uninstall,
    /// Uninstall one that couldn't undo what it changed outside Irori, leaving that as it is.
    UninstallAnyway,
}

impl Do {
    /// What the catalog's `busy` says the server is doing.
    fn from_busy(busy: &str) -> Option<Self> {
        match busy {
            "installing" => Some(Self::Install),
            "updating" => Some(Self::Update),
            "uninstalling" => Some(Self::Uninstall),
            _ => None,
        }
    }
}

/// The page's copy of the catalog, and how it's kept fresh.
#[derive(Debug, Clone, Copy)]
struct Watch {
    catalog: RwSignal<Vec<CatalogEntry>>,
    trouble: RwSignal<Option<String>>,
    /// What the last failed refresh said, while it's the trouble shown. Only that is cleared
    /// once the server answers again; an Install's own failure stays until it's dealt with.
    lost: StoredValue<Option<String>>,
    /// The extension whose Uninstall was refused because it couldn't undo what it changed
    /// outside Irori, and that refusal: the banner offers to uninstall it anyway.
    anyway: RwSignal<Option<(String, String)>>,
}

impl Watch {
    /// Reads the catalog again. A failure keeps the last one, and says so.
    async fn refresh(self) {
        match api::fetch_catalog().await {
            Ok(entries) => {
                self.show(entries);
                if let Some(lost) = self.lost.try_get_value().flatten() {
                    let _ = self.lost.try_set_value(None);
                    let _ = self.trouble.try_update(|shown| {
                        if shown.as_deref() == Some(lost.as_str()) {
                            *shown = None;
                        }
                    });
                }
            }
            Err(why) => {
                let _ = self.lost.try_set_value(Some(why.clone()));
                let _ = self.trouble.try_set(Some(why));
            }
        }
    }

    /// The same catalog again draws nothing again: a settings form open over the page keeps
    /// what's typed in it, and a card its focus.
    fn show(self, entries: Vec<CatalogEntry>) {
        let same = self
            .catalog
            .try_with_untracked(|shown| *shown == entries)
            .unwrap_or(true);
        if !same {
            let _ = self.catalog.try_set(entries);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn act(
    id: String,
    what: Do,
    busy: RwSignal<Option<String>>,
    watch: Watch,
    trouble: RwSignal<Option<String>>,
    approve_full_access: bool,
    updating: Updating,
) {
    // Which of its buttons says it's working: read by the card, which is drawn again each
    // time the catalog is.
    updating.0.set((what == Do::Update).then(|| id.clone()));
    busy.set(Some(id.clone()));
    spawn_local(async move {
        let result = match what {
            Do::Install => api::install_extension(&id, approve_full_access, false).await,
            Do::Update => api::install_extension(&id, approve_full_access, true).await,
            Do::Uninstall => api::uninstall_extension(&id, false).await,
            Do::UninstallAnyway => api::uninstall_extension(&id, true).await,
        };
        let _ = watch.anyway.try_set(match &result {
            Err(refused) if refused.undo_failed => Some((id.clone(), refused.error.clone())),
            _ => None,
        });
        match result {
            Ok(()) => {
                trouble.set(None);
                watch.refresh().await;
                settle(&id, watch.catalog).await;
            }
            // Refused only because it's underway already, from another tab, before a reload or
            // by Irori's own update entity: nothing to put right. The card shows that work
            // from the catalog, which the page keeps reading until it's done.
            Err(refused) if refused.underway.is_some() => watch.refresh().await,
            Err(refused) => trouble.set(Some(refused.error)),
        }
        let _ = busy.try_set(None);
    });
}

/// Keeps this page's own action showing as underway until it has visibly finished, instead of
/// clearing `busy` — and so the button — the instant the HTTP request returns. "Installed"
/// (`entry.installed`, which decides Install vs. Uninstall) turns true as soon as the package is
/// on disk and supervised; for most extensions that's also when they're ready, but Zigbee
/// downloads Node.js and installs Zigbee2MQTT the first time it runs, entirely after that point
/// — `state` stays `starting`/`degraded` while that's happening. Showing a plain, clickable
/// "Uninstall" before that settles reads as the extension being ready when it isn't.
///
/// It reads the page's catalog, which is read again every second while this is waiting, and
/// gives up after `SETTLE_TIMEOUT`. What the server is still doing shows on the card anyway.
async fn settle(id: &str, catalog: RwSignal<Vec<CatalogEntry>>) {
    let mut waited = Duration::ZERO;
    while waited < SETTLE_TIMEOUT {
        let Some(settling) = catalog.try_with_untracked(|entries| {
            entries
                .iter()
                .find(|entry| entry.id == id)
                .is_some_and(|entry| {
                    entry.busy.is_some()
                        || matches!(entry.state.as_deref(), Some("starting" | "degraded"))
                })
        }) else {
            return;
        };
        if !settling {
            return;
        }
        gloo_timers::future::sleep(SETTLE_POLL).await;
        waited += SETTLE_POLL;
    }
}

/// What a protocol found that Irori has no entity kind for, and that isn't on a device in the
/// home (those are listed on their device's page): "Also found a cover and a fan, which Irori
/// doesn't support yet."
fn unplaced_unmodeled(id: &str) -> Option<String> {
    let live = expect_context::<crate::Live>();
    live.home.with(|home| {
        let extension = home
            .extensions
            .iter()
            .find(|(extension, _)| extension.as_str() == id)
            .map(|(_, extension)| extension)?;
        // A protocol extension's devices carry its id as their protocol.
        let in_home = |device: &irori_types::UniqueId| {
            home.devices
                .iter()
                .any(|d| &d.unique_id == device && d.protocol.as_str() == id)
        };
        let mut platforms: Vec<String> = extension
            .unmodeled
            .iter()
            .filter(|entry| !entry.device_unique_id.as_ref().is_some_and(in_home))
            .map(|entry| entry.platform.as_str().replace('_', " "))
            .collect();
        platforms.sort();
        platforms.dedup();
        (!platforms.is_empty()).then(|| {
            format!(
                "Also found {}, which Irori does not support yet.",
                platforms.join(", ")
            )
        })
    })
}

/// Whether a newer version than the one installed is there to update to.
fn outdated(entry: &CatalogEntry) -> bool {
    entry
        .installed_version
        .as_ref()
        .is_some_and(|installed| *installed != entry.version)
}

/// Shown when a manifest omits `author`, `license`, or `source`.
const NOT_GIVEN: &str = "not given";

fn metadata_value(value: Option<&str>) -> &str {
    value.filter(|s| !s.is_empty()).unwrap_or(NOT_GIVEN)
}

/// Compact author and license summary for an extension card.
fn byline_text(author: Option<&str>, license: Option<&str>) -> String {
    format!(
        "By {} · {}",
        metadata_value(author),
        metadata_value(license)
    )
}

/// Author, license and source rows for extension details and install confirmations.
fn metadata_rows(
    author: Option<String>,
    license: Option<String>,
    source: Option<String>,
) -> impl IntoView {
    let author_text = metadata_value(author.as_deref()).to_owned();
    let license_text = metadata_value(license.as_deref()).to_owned();
    let source_link = source.filter(|s| !s.is_empty());
    view! {
        <dl class="ext-meta">
            <dt>"Author"</dt>
            <dd>{author_text}</dd>
            <dt>"License"</dt>
            <dd>{license_text}</dd>
            <dt>"Source"</dt>
            <dd>
                {match source_link {
                    Some(url) => {
                        let href = url.clone();
                        view! {
                            <a href=href target="_blank" rel="noopener noreferrer">{url}</a>
                        }
                        .into_any()
                    }
                    None => view! { <span>{NOT_GIVEN}</span> }.into_any(),
                }}
            </dd>
        </dl>
    }
}

/// The version to show for an extension: the one running, and the newer one when the catalog
/// has moved on. An installed extension stays as it was until it's updated.
fn version_words(entry: &CatalogEntry) -> String {
    match &entry.installed_version {
        Some(installed) if *installed != entry.version => {
            format!("{installed} · {} available", entry.version)
        }
        Some(installed) => installed.clone(),
        None => entry.version.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(id, value)| ((*id).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn the_mark_is_for_trouble_nobody_has_cleared() {
        let none = BTreeMap::new();
        // Nothing wrong, no mark.
        assert!(!troubled("demo", None, &none, &none));
        // An error in its log, or Irori saying it failed, is a mark.
        let errors = map(&[("zigbee", "12:00 ERROR no dongle")]);
        assert!(troubled("zigbee", None, &errors, &none));
        assert!(troubled("cast", Some("exited"), &none, &none));
        // Somebody else's error isn't.
        assert!(!troubled("demo", None, &errors, &none));
        // Cleared, it stays off...
        let cleared = map(&[("zigbee", &trouble_of(None, Some("12:00 ERROR no dongle")))]);
        assert!(!troubled("zigbee", None, &errors, &cleared));
        // ...until the trouble is a different one: a newer error, or a failure.
        let newer = map(&[("zigbee", "12:05 ERROR no dongle")]);
        assert!(troubled("zigbee", None, &newer, &cleared));
        assert!(troubled("zigbee", Some("exited"), &errors, &cleared));
    }

    #[test]
    fn missing_extension_metadata_shows_not_given() {
        assert_eq!(metadata_value(Some("Irori")), "Irori");
        assert_eq!(metadata_value(None), "not given");
        assert_eq!(metadata_value(Some("")), "not given");
        assert_eq!(
            byline_text(Some("Irori"), Some("Apache-2.0")),
            "By Irori · Apache-2.0"
        );
        assert_eq!(byline_text(None, Some("MIT")), "By not given · MIT");
        assert_eq!(byline_text(Some("Ada"), None), "By Ada · not given");
        assert_eq!(byline_text(None, None), "By not given · not given");
    }

    #[test]
    fn preview_deserializes_with_and_without_metadata() {
        let full: api::ExtensionPreview = serde_json::from_value(serde_json::json!({
            "id": "weather",
            "name": "Weather",
            "version": "1.0.0",
            "description": "Local weather",
            "author": "Ada Lovelace",
            "license": "MIT OR Apache-2.0",
            "source": "https://example.com/ada/weather",
            "full_access": true,
            "network": ["api.weather.example"]
        }))
        .expect("parses full preview");
        assert_eq!(full.author.as_deref(), Some("Ada Lovelace"));
        assert_eq!(full.license.as_deref(), Some("MIT OR Apache-2.0"));
        assert_eq!(
            full.source.as_deref(),
            Some("https://example.com/ada/weather")
        );
        assert!(full.full_access);

        let minimal: api::ExtensionPreview = serde_json::from_value(serde_json::json!({
            "id": "bare",
            "name": "Bare",
            "version": "0.1.0"
        }))
        .expect("parses minimal preview");
        assert_eq!(metadata_value(minimal.author.as_deref()), "not given");
        assert_eq!(metadata_value(minimal.license.as_deref()), "not given");
        assert_eq!(metadata_value(minimal.source.as_deref()), "not given");
        assert!(!minimal.full_access);
    }
}
