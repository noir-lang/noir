import React, { useEffect, useId, useRef, useState, type KeyboardEvent, type ReactNode } from 'react';
import Link from '@docusaurus/Link';
import { useHistory } from '@docusaurus/router';
import useBaseUrl from '@docusaurus/useBaseUrl';
import { useDocsContextualSearchTags, useDocsVersionCandidates } from '@docusaurus/plugin-content-docs/client';
import styles from './styles.module.css';

const PAGE_SIZE = 5;
const MAX_HEADINGS = 3;
const DEBOUNCE_MS = 150;

const FAILED =
  process.env.NODE_ENV === 'production'
    ? 'Search could not load. Check your connection and try again.'
    : 'Search needs a built site: run "yarn build", then "yarn production:serve".';

// The parts of Pagefind's browser API used here: https://pagefind.app/docs/api/
interface Page {
  url: string;
  meta: { title?: string };
  excerpt: string;
  sub_results: { url: string; title: string; excerpt: string }[];
}
interface Pagefind {
  options(options: { baseUrl: string; excerptLength: number; excerptEllipsis: string }): Promise<void>;
  search(
    term: string,
    options: { filters: Record<string, { any: string[] }> },
  ): Promise<{ results: { data(): Promise<Page> }[] }>;
  destroy(): Promise<void>;
}

interface Row {
  href: string;
  title: string;
  excerpt: string;
  /** The folders above a page; absent on the rows of its headings. */
  trail?: string;
}
type Outcome = { term: string; total: number; rows: Row[] } | 'failed' | null;

async function searchIndex(baseUrl: string, term: string, tags: string[], limit: number) {
  const url = `${baseUrl}pagefind/pagefind.js`;
  const pagefind: Pagefind = await import(/* webpackIgnore: true */ url);
  try {
    await pagefind.options({ baseUrl, excerptLength: 20, excerptEllipsis: '…' });
    const { results } = await pagefind.search(term, { filters: { docusaurus_tag: { any: tags } } });
    const pages = await Promise.all(results.slice(0, limit).map((result) => result.data()));
    return { total: results.length, pages };
  } catch (error) {
    // Pagefind keeps failing after a failed start; the next search needs a new instance.
    await pagefind.destroy();
    throw error;
  }
}

function toRows(page: Page, versionPath: string): Row[] {
  const folders = page.url.slice(versionPath.length).split('/').filter(Boolean).slice(0, -1);
  return [
    {
      href: page.url,
      title: page.meta.title ?? page.url,
      excerpt: page.excerpt,
      trail: folders.join(' › ').replace(/[-_]/g, ' '),
    },
    ...page.sub_results
      .filter(({ url }) => url !== page.url)
      .slice(0, MAX_HEADINGS)
      .map(({ url, title, excerpt }) => ({ href: url, title, excerpt })),
  ];
}

/** Pagefind escapes `<` and `>` in page text, so its `<mark>` tags are the only markup in an excerpt. */
function Excerpt({ html }: { html: string }): ReactNode {
  return html.split(/<mark>(.*?)<\/mark>/).map((part, i) => {
    const text = part.replaceAll('&lt;', '<').replaceAll('&gt;', '>');
    return i % 2 ? <mark key={i}>{text}</mark> : text;
  });
}

interface Props {
  initialQuery?: string;
  /** Closes the dialog around the panel, if it is in one. */
  onClose?: () => void;
}

/** The search box and its results, limited to the docs version being read. */
export default function SearchPanel({ initialQuery = '', onClose }: Props): ReactNode {
  const baseUrl = useBaseUrl('/');
  const history = useHistory();
  // Both hooks resolve to the version being read, else the preferred one, else the latest.
  const tags = useDocsContextualSearchTags().join(' ');
  const version = useDocsVersionCandidates()[0];

  const input = useRef<HTMLInputElement>(null);
  const listId = useId();
  const [query, setQuery] = useState(initialQuery);
  const [limit, setLimit] = useState(PAGE_SIZE);
  const [active, setActive] = useState(0);
  const [outcome, setOutcome] = useState<Outcome>(null);

  const term = query.trim();
  const found = outcome === 'failed' ? null : outcome;
  const rows = found?.rows ?? [];

  useEffect(() => {
    if (!term) {
      setOutcome(null);
      return undefined;
    }
    let superseded = false;
    const timer = setTimeout(async () => {
      let next: Outcome;
      try {
        const { total, pages } = await searchIndex(baseUrl, term, tags.split(' '), limit);
        next = { term, total, rows: pages.flatMap((page) => toRows(page, version.path)) };
      } catch {
        next = 'failed';
      }
      if (!superseded) setOutcome(next);
    }, DEBOUNCE_MS);
    return () => {
      superseded = true;
      clearTimeout(timer);
    };
  }, [term, limit, tags, version.path, baseUrl]);

  const onKeyDown = (event: KeyboardEvent) => {
    if (event.nativeEvent.isComposing) return;
    if ((event.key === 'ArrowDown' || event.key === 'ArrowUp') && rows.length) {
      event.preventDefault();
      const next = (active + (event.key === 'ArrowDown' ? 1 : rows.length - 1)) % rows.length;
      setActive(next);
      document.getElementById(`${listId}-${next}`)?.scrollIntoView({ block: 'nearest' });
    } else if (event.key === 'Enter' && found?.term === term && rows[active]) {
      event.preventDefault();
      onClose?.();
      history.push(rows[active].href);
    }
  };

  let status = `Search the ${version.label} docs.`;
  if (outcome === 'failed') status = FAILED;
  else if (found?.total) status = `${found.total} ${found.total === 1 ? 'page' : 'pages'} in the ${version.label} docs`;
  else if (found) status = `No results for “${found.term}” in the ${version.label} docs.`;
  else if (term) status = 'Searching…';

  return (
    <div className={styles.panel}>
      <div className={styles.header}>
        <input
          ref={input}
          autoFocus
          className={styles.input}
          type="text"
          enterKeyHint="go"
          placeholder="Search the docs"
          aria-label="Search the docs"
          autoComplete="off"
          spellCheck={false}
          role="combobox"
          aria-expanded={rows.length > 0}
          aria-controls={listId}
          aria-activedescendant={rows.length ? `${listId}-${active}` : undefined}
          value={query}
          onChange={(event) => {
            setQuery(event.target.value);
            setLimit(PAGE_SIZE);
            setActive(0);
          }}
          onKeyDown={onKeyDown}
        />
        {onClose && (
          <button type="button" className={styles.close} onClick={onClose}>
            Close
          </button>
        )}
      </div>
      <div className={styles.body}>
        <p className={styles.status} role="status">
          {status}
        </p>
        <div id={listId} role="listbox" aria-label="Search results">
          {rows.map((row, i) => (
            <Link
              key={`${i} ${row.href}`}
              id={`${listId}-${i}`}
              role="option"
              aria-selected={i === active}
              tabIndex={-1}
              className={row.trail === undefined ? styles.heading : styles.page}
              to={row.href}
              onClick={onClose}
              onMouseMove={() => setActive(i)}
            >
              {row.trail && <span className={styles.trail}>{row.trail}</span>}
              <span className={styles.title}>{row.title}</span>
              <span className={styles.excerpt}>
                <Excerpt html={row.excerpt} />
              </span>
            </Link>
          ))}
        </div>
        {found && found.total > limit && (
          <button
            type="button"
            className={styles.more}
            onClick={() => {
              setLimit(limit + PAGE_SIZE);
              input.current?.focus();
            }}
          >
            Show more results
          </button>
        )}
      </div>
    </div>
  );
}
