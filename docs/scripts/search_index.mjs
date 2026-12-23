// Builds the search index of the finished site into `build/pagefind`, then queries it with the
// `pagefind.js` that readers load: a broken index otherwise goes unnoticed until someone searches.
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { close, createIndex } from 'pagefind';

const DOCS_DIR = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const BUILD_DIR = path.join(DOCS_DIR, 'build');
const BUNDLE_DIR = path.join(BUILD_DIR, 'pagefind');

// Text that repeats on every page and would match unrelated queries.
const EXCLUDE_SELECTORS = [
  'nav',
  '.theme-doc-version-badge',
  '.theme-doc-version-banner',
  '.theme-doc-toc-mobile',
  '.theme-doc-footer',
  // Its zero-width text would end up in every heading's title.
  '.hash-link',
  // KaTeX renders each formula twice; this copy is hidden by `custom.css`.
  '.katex-html',
];

// In every served version, each query must have results; the build only warns when its page is not near the top.
// A page that moves needs its new path here, next to the old one that older versions still use.
const PROBES = {
  BoundedVec: ['libraries/standard_library/containers/boundedvec'],
  assert: ['language/assert'],
  oracles: ['guides/oracles', 'language/oracles'],
};
const PROBE_DEPTH = 10;

// Only the index sees the stamped page; the served file stays as built.
function stamp(html, tag) {
  const stamped = html.replace(
    /<article(?=[\s>])([^>]*)>/,
    (_, attributes) =>
      `<article data-pagefind-body${attributes}><span hidden data-pagefind-filter="docusaurus_tag:${tag}"></span>`,
  );
  if (stamped === html) throw new Error('the page has no <article>');
  return stamped;
}

/** Returns the number of pages added under each version's tag. */
async function buildIndex() {
  const { index, errors } = await createIndex({ forceLanguage: 'en', excludeSelectors: EXCLUDE_SELECTORS });
  if (!index) throw new Error(errors.join('\n'));

  const built = {};
  const files = fs.readdirSync(BUILD_DIR, { recursive: true }).filter((file) => file.endsWith('.html'));
  for (const file of files) {
    const html = fs.readFileSync(path.join(BUILD_DIR, file), 'utf8');
    // The class Docusaurus puts on the content of a docs page, and on nothing else.
    if (!html.includes('theme-doc-markdown')) continue;

    // Relative to the site root; the browser adds the base URL.
    const url = `/${file
      .replaceAll(path.sep, '/')
      .replace(/(^|\/)index\.html$/, '$1')
      .replace(/\.html$/, '')}`;
    try {
      const tag = html.match(/ name="docusaurus_tag" content="(docs-[\w.-]+)"/)?.[1];
      if (!tag) throw new Error('the page has no docusaurus_tag');
      const { errors } = await index.addHTMLFile({ url, content: stamp(html, tag) });
      if (errors.length) throw new Error(errors.join('; '));
      built[tag] = (built[tag] ?? 0) + 1;
    } catch (error) {
      throw new Error(`Cannot index ${file}`, { cause: error });
    }
  }

  const written = await index.writeFiles({ outputPath: BUNDLE_DIR });
  if (written.errors.length) throw new Error(written.errors.join('\n'));
  return built;
}

/** Serves the bundle on a loopback port and loads its `pagefind.js`, which expects a browser. */
async function loadBundle() {
  const server = http.createServer((request, response) => {
    const file = path.join(BUNDLE_DIR, new URL(request.url, 'http://localhost').pathname);
    if (fs.existsSync(file)) response.end(fs.readFileSync(file));
    else response.writeHead(404).end();
  });
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve));

  Object.assign(globalThis, {
    window: globalThis,
    document: { documentElement: { lang: 'en' }, querySelector: () => null, currentScript: null },
    location: new URL('http://localhost/'),
  });
  const pagefind = await import(pathToFileURL(path.join(BUNDLE_DIR, 'pagefind.js')).href);
  await pagefind.options({ basePath: `http://127.0.0.1:${server.address().port}/` });
  await pagefind.init();
  return { pagefind, server };
}

async function checkIndex(built) {
  const { pagefind, server } = await loadBundle();
  const failures = [];
  try {
    const indexed = (await pagefind.filters()).docusaurus_tag ?? {};
    const versions = JSON.parse(fs.readFileSync(path.join(DOCS_DIR, 'versions.json'), 'utf8'));
    for (const version of ['current', ...versions]) {
      const tag = `docs-default-${version}`;
      console.log(`[search] ${version}: ${indexed[tag] ?? 0} pages`);
      if (!built[tag] || indexed[tag] !== built[tag]) {
        failures.push(`${version}: ${indexed[tag] ?? 0} pages indexed, ${built[tag] ?? 0} built`);
        continue;
      }
      for (const [query, expected] of Object.entries(PROBES)) {
        const { results } = await pagefind.search(query, { filters: { docusaurus_tag: tag } });
        const hits = await Promise.all(results.slice(0, PROBE_DEPTH).map((result) => result.data()));
        if (!hits.length) {
          failures.push(`${version}: "${query}" finds nothing`);
        } else if (!hits.some(({ url }) => expected.some((page) => url.endsWith(`/${page}`)))) {
          console.warn(
            `[search] ${version}: "${query}" does not find ${expected.join(' or ')} in its first ${PROBE_DEPTH} ` +
              'results. If the page moved, add its new path to PROBES in docs/scripts/search_index.mjs.',
          );
        }
      }
    }
  } finally {
    await pagefind.destroy();
    server.close();
  }
  if (failures.length) throw new Error(`The search index is broken:\n${failures.join('\n')}`);
}

try {
  await checkIndex(await buildIndex());
} finally {
  await close();
}
