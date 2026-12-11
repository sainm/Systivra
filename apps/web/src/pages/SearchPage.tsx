import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import { Link, useParams, useSearchParams } from "react-router-dom";
import type { MessageKey } from "../i18n";
import { useT } from "../i18n";
import { getEvidence, retrieve } from "../lib/api";
import { useAsyncAction } from "../lib/useAsyncAction";
import { asLocator, type PdfLocator } from "../lib/types";
import type {
  DocType,
  EvidenceResponse,
  Me,
  Membership,
  RetrievalResponse,
  RetrievedChunk,
} from "../lib/types";
import { AppShell } from "../components/AppShell";
import { EmptyState, ErrorNotice } from "../components/ui";

const DOC_TYPES: DocType[] = [
  "DETAILED_DESIGN",
  "BASIC_DESIGN",
  "UI_SPEC",
  "DB_SPEC",
  "API_SPEC",
  "TEST_SPEC",
  "REQUIREMENT",
  "MANUAL",
  "OTHER",
];

const SEARCH_CACHE_TTL_MS = 60_000;
const searchCache = new Map<string, { at: number; response: RetrievalResponse }>();
const inFlightSearches = new Map<string, Promise<RetrievalResponse>>();
let cacheGeneration = 0;

export function clearSearchCache() {
  cacheGeneration += 1;
  searchCache.clear();
  inFlightSearches.clear();
}

function pageRange(locator: PdfLocator): string {
  if (locator.kind === "xlsx") {
    return [locator.sheet, locator.range].filter(Boolean).join(" ") || "—";
  }
  if (locator.kind === "docx") {
    return (locator.section_path ?? []).join(" / ") || "—";
  }
  if (!locator.page) return "—";
  if (locator.page_end && locator.page_end !== locator.page) {
    return `${locator.page}–${locator.page_end}`;
  }
  return String(locator.page);
}

function sourceHref(projectId: string, result: RetrievedChunk, locator: PdfLocator): string {
  const params = new URLSearchParams({
    revision: result.revision_id,
    page: String(locator.page ?? 1),
    quote: result.quote,
  });
  return `/projects/${projectId}/documents/${result.document_id}?${params}`;
}

export function SearchPage({
  me,
  membership,
  onLoggedOut,
}: {
  me: Me;
  membership: Membership;
  onLoggedOut: () => void;
}) {
  const { t } = useT();
  const { pid = "" } = useParams();
  const [searchParams, setSearchParams] = useSearchParams();
  const initialQuery = searchParams.get("q") ?? "";
  const initialType = (searchParams.get("type") as DocType | null) ?? "";
  const revisionFilter = searchParams.get("revision") ?? "";
  const [query, setQuery] = useState(initialQuery);
  const [docType, setDocType] = useState<DocType | "">(initialType);
  const [inspect, setInspect] = useState(searchParams.get("inspect") === "1");
  const requestedRerank = searchParams.get("rerank") === "1";
  const [rerank, setRerank] = useState(requestedRerank);
  const [loaded, setLoaded] = useState<{ key: string; response: RetrievalResponse } | null>(null);
  const scopeKey = JSON.stringify([pid, revisionFilter, initialQuery.trim(), initialType, requestedRerank]);
  const response = loaded?.key === scopeKey ? loaded.response : null;
  const degraded = response?.degraded ?? [];
  const resultSource = (result: RetrievedChunk) => response?.sources.find(
    (source) => source.id === result.document_id && source.revision_id === result.revision_id,
  );
  const [selected, setSelected] = useState<RetrievedChunk | null>(null);
  const [evidence, setEvidence] = useState<EvidenceResponse | null>(null);
  const triggerRef = useRef<HTMLElement | null>(null);
  const drawerCloseRef = useRef<HTMLButtonElement | null>(null);
  const hadSelectionRef = useRef(false);

  const searchAction = useAsyncAction();
  const evidenceAction = useAsyncAction();
  const { loading: searchLoading, error: searchError, run: runSearchAction, reset: resetSearch } = searchAction;
  const {
    loading: evidenceLoading,
    error: evidenceError,
    run: runEvidence,
    reset: resetEvidence,
  } = evidenceAction;

  const runSearch = useCallback(
    async (text: string, type: DocType | "", options?: { force?: boolean; rerank?: boolean }) => {
      const trimmed = text.trim();
      if (!trimmed) return;

      setSelected(null);
      setEvidence(null);
      resetEvidence();
      triggerRef.current = null;

      const useRerank = options?.rerank ?? false;
      const key = JSON.stringify([pid, revisionFilter, trimmed, type, useRerank]);
      const generation = cacheGeneration;
      const cached = searchCache.get(key);
      if (!options?.force && cached && Date.now() - cached.at < SEARCH_CACHE_TTL_MS) {
        resetSearch();
        setLoaded({ key, response: cached.response });
        return;
      }

      let request = inFlightSearches.get(key);
      if (!request) {
        request = retrieve(pid, {
          query: trimmed,
          filters: {
            ...(type ? { doc_types: [type] } : {}),
            ...(revisionFilter ? { revision_id: revisionFilter } : {}),
          },
          top_k: 12,
          rerank: useRerank,
        });
        inFlightSearches.set(key, request);
        void request
          .finally(() => {
            if (inFlightSearches.get(key) === request) inFlightSearches.delete(key);
          })
          .catch(() => undefined);
      }

      await runSearchAction(async (isCurrent) => {
        const result = await request;
        if (generation !== cacheGeneration) return;
        searchCache.set(key, { at: Date.now(), response: result });
        if (isCurrent()) setLoaded({ key, response: result });
      });
    },
    [pid, revisionFilter, resetEvidence, resetSearch, runSearchAction],
  );

  useEffect(() => {
    setQuery(initialQuery);
    setDocType(initialType);
    setRerank(requestedRerank);
    if (initialQuery) void runSearch(initialQuery, initialType, { rerank: requestedRerank });
  }, [initialQuery, initialType, requestedRerank, runSearch]);

  function submit(event: FormEvent) {
    event.preventDefault();
    if (!query.trim()) return;

    const next = new URLSearchParams();
    next.set("q", query.trim());
    if (docType) next.set("type", docType);
    if (revisionFilter) next.set("revision", revisionFilter);
    if (inspect) next.set("inspect", "1");
    if (rerank) next.set("rerank", "1");

    const nextKey = `${query.trim()}\u0000${docType}\u0000${inspect}\u0000${rerank}`;
    const currentKey = `${initialQuery}\u0000${initialType}\u0000${
      searchParams.get("inspect") === "1"
    }\u0000${searchParams.get("rerank") === "1"}`;
    if (nextKey === currentKey) {
      void runSearch(query, docType, { force: true, rerank });
    } else {
      setSearchParams(next);
    }
  }

  async function openEvidence(result: RetrievedChunk, trigger?: HTMLElement) {
    if (trigger) triggerRef.current = trigger;
    setSelected(result);
    setEvidence(null);

    const evidenceId = result.evidence_id;
    if (!evidenceId) {
      resetEvidence();
      return;
    }

    await runEvidence(async (isCurrent) => {
      const loaded = await getEvidence(evidenceId);
      if ((loaded.revision_id && loaded.revision_id !== result.revision_id)
        || (loaded.document_id && loaded.document_id !== result.document_id)) {
        throw new Error(t("document.requestedRevisionMissing"));
      }
      if (isCurrent()) setEvidence(loaded);
    });
  }

  const closeEvidence = useCallback(() => {
    setSelected(null);
    setEvidence(null);
    resetEvidence();
    const trigger = triggerRef.current;
    triggerRef.current = null;
    trigger?.focus();
  }, [resetEvidence]);

  useEffect(() => {
    if (!selected) return;
    function onKeyDown(event: KeyboardEvent) {
      if (event.key === "Escape") {
        event.preventDefault();
        closeEvidence();
      }
    }
    document.addEventListener("keydown", onKeyDown);
    return () => document.removeEventListener("keydown", onKeyDown);
  }, [selected, closeEvidence]);

  useEffect(() => {
    if (!selected) {
      hadSelectionRef.current = false;
      return;
    }

    if (!hadSelectionRef.current) {
      drawerCloseRef.current?.focus();
      hadSelectionRef.current = true;
    }

    if (!window.matchMedia("(max-width: 900px)").matches) return;
    document.body.classList.add("drawer-open");
    return () => document.body.classList.remove("drawer-open");
  }, [selected]);

  const locator = selected ? asLocator(selected.locator) : null;
  const selectedSource = selected ? resultSource(selected) : undefined;

  return (
    <AppShell me={me} project={membership} active="search" onLoggedOut={onLoggedOut}>
      <div className="page-head">
        <div>
          <h1 className="page-title">{t("search.title")}</h1>
          <p className="page-subtitle">{t("search.subtitle")}</p>
        </div>
        {response ? (
          <div className="row">
            <span className="chip">
              {t("search.candidates")}: {response.stats.candidates}
            </span>
            <span className="chip num">{response.stats.latency_ms} ms</span>
            {degraded.length > 0 ? (
              <span className="badge badge-warn">
                {t("search.degraded")}: {degraded.length}
              </span>
            ) : null}
          </div>
        ) : null}
      </div>

      <form className="panel panel-body search-form" onSubmit={submit}>
        <div className="filters">
          {revisionFilter ? (
            <span className="chip chip-accent" title={revisionFilter}>
              {t("search.revisionScoped")}: {revisionFilter.slice(0, 8)}
            </span>
          ) : null}
          <input
            className="input search-query"
            placeholder={t("search.placeholder")}
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            autoFocus
          />
          <select
            className="select"
            value={docType}
            onChange={(event) => setDocType(event.target.value as DocType | "")}
            aria-label={t("search.docType")}
          >
            <option value="">{t("common.all")}</option>
            {DOC_TYPES.map((type) => (
              <option key={type} value={type}>
                {t(`docType.${type}` as MessageKey)}
              </option>
            ))}
          </select>
          <label className="check">
            <input
              type="checkbox"
              checked={rerank}
              onChange={(event) => setRerank(event.target.checked)}
            />
            {t("search.rerank")}
          </label>
          <label className="check">
            <input
              type="checkbox"
              checked={inspect}
              onChange={(event) => setInspect(event.target.checked)}
            />
            {t("search.inspect")}
          </label>
          <button className="btn btn-primary" type="submit" disabled={searchLoading}>
            {searchLoading ? t("search.searching") : t("search.submit")}
          </button>
        </div>
      </form>

      {searchError ? (
        <div className="page-error">
          <ErrorNotice error={searchError} onRetry={() => void runSearch(query, docType, { rerank })} />
        </div>
      ) : null}

      {inspect && response ? (
        <div className="row row-wrap inspect-strip">
          <span className="chip">{t("search.strategy")}: {response.selected_strategy}</span>
          <span>{response.strategy_reason}</span>
          {response.stages.map((stage) => (
            <span className="chip" key={stage.seq}>{stage.stage}: {stage.kept}/{stage.candidates}</span>
          ))}
          {degraded.map((item) => (
            <span key={item} className="badge badge-warn">{item}</span>
          ))}
        </div>
      ) : null}

      <div className={`search-layout${selected ? " has-evidence" : ""}`}>
        <section className="stack results-pane">
          {searchLoading ? (
            <div className="panel panel-body stack">
              <div className="skeleton skeleton-50" />
              <div className="skeleton skeleton-80" />
              <div className="skeleton skeleton-65" />
            </div>
          ) : response && response.chunks.length === 0 ? (
            <div className="panel">
              <EmptyState title={t("search.empty")} hint={t("search.emptyHint")} />
            </div>
          ) : !response ? (
            <div className="panel">
              <EmptyState title={t("search.title")} hint={t("search.placeholder")} />
            </div>
          ) : (
            <>
              <div className="row row-between">
                <span className="panel-title">
                  {t("search.results")} · {response.chunks.length}
                </span>
              </div>
              {response.chunks.map((result) => {
                const resultLocator = asLocator(result.locator);
                const source = resultSource(result);
                return (
                  <article
                    key={result.chunk_id}
                    className="result-card"
                    data-selected={selected?.chunk_id === result.chunk_id}
                  >
                    <div className="result-head">
                      <div>
                        <div className="result-title">{source?.title ?? result.document_id}</div>
                        <div className="result-meta">
                          {source && t(`docType.${source.doc_type}` as MessageKey)} ·{" "}
                          {resultLocator.kind === "xlsx" || resultLocator.kind === "docx"
                            ? pageRange(resultLocator)
                            : resultLocator.kind === "pptx"
                              ? `${t("search.slide")} ${resultLocator.slide ?? "—"}`
                              : `${t("search.page")} ${pageRange(resultLocator)}`}
                        </div>
                        {inspect ? (
                          <div className="result-inspect">
                            <span className="chip num">
                              {t("search.score")}: {result.score.toFixed(4)}
                            </span>
                            {(result.recall_sources ?? []).map((source) => (
                              <span key={source} className="chip">
                                {source}
                              </span>
                            ))}
                          </div>
                        ) : null}
                      </div>
                    </div>
                    <div>
                      <div className="label">{t("search.quote")}</div>
                      <div className="quote quote-clamp">{result.quote}</div>
                    </div>
                    <div className="result-actions">
                      {result.evidence_id ? (
                        <button
                          className="btn btn-primary btn-sm"
                          onClick={(event) => void openEvidence(result, event.currentTarget)}
                        >
                          {t("search.openEvidence")}
                        </button>
                      ) : (
                        <Link
                          className="btn btn-primary btn-sm"
                          to={sourceHref(pid, result, resultLocator)}
                        >
                          {t("evidence.openSource")}
                        </Link>
                      )}
                    </div>
                  </article>
                );
              })}
            </>
          )}
        </section>

        {selected ? (
          <>
            <div className="drawer-backdrop" onClick={closeEvidence} aria-hidden="true" />
            <aside className="drawer search-drawer" aria-label={t("evidence.title")}>
              <div className="drawer-head">
                <span className="panel-title">{t("evidence.title")}</span>
                <button
                  ref={drawerCloseRef}
                  className="btn btn-ghost btn-sm"
                  onClick={closeEvidence}
                  aria-label={t("common.close")}
                >
                  {t("common.close")}
                </button>
              </div>
              <div className="drawer-body">
                <div className="evidence-doc">
                  <strong>{selectedSource?.title ?? selected.document_id}</strong>
                  <span className="result-meta">
                    {selectedSource && t(`docType.${selectedSource.doc_type}` as MessageKey)} ·{" "}
                    {t("evidence.page")} {locator ? pageRange(locator) : "—"}
                  </span>
                </div>
                {evidenceLoading ? (
                  <div className="skeleton skeleton-80" />
                ) : evidenceError ? (
                  <ErrorNotice
                    error={evidenceError}
                    onRetry={() => void openEvidence(selected)}
                  />
                ) : evidence ? (
                  <>
                    <div className="label">{t("evidence.quote")}</div>
                    <div className="quote">{evidence.quote}</div>
                    {evidence.context_before ? (
                      <div>
                        <div className="label">{t("evidence.contextBefore")}</div>
                        <div className="context">{evidence.context_before}</div>
                      </div>
                    ) : null}
                    {evidence.context_after ? (
                      <div>
                        <div className="label">{t("evidence.contextAfter")}</div>
                        <div className="context">{evidence.context_after}</div>
                      </div>
                    ) : null}
                    <Link
                      className="btn btn-primary"
                      to={sourceHref(pid, selected, locator ?? {})}
                    >
                      {t("evidence.openSource")}
                    </Link>
                  </>
                ) : (
                  <p className="muted drawer-empty">{t("evidence.missing")}</p>
                )}
              </div>
            </aside>
          </>
        ) : null}
      </div>
    </AppShell>
  );
}
