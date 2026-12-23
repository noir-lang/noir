import React, { type ReactNode } from 'react';
import BrowserOnly from '@docusaurus/BrowserOnly';
import Head from '@docusaurus/Head';
import { PageMetadata, useSearchQueryString } from '@docusaurus/theme-common';
import Layout from '@theme/Layout';
import SearchPanel from '@site/src/components/Search/SearchPanel';

/** `/search?q=…` is a public address: links and browsers' saved search engines use it. */
export default function SearchPage(): ReactNode {
  const [query, setQuery] = useSearchQueryString();
  return (
    <Layout>
      <PageMetadata title="Search" />
      <Head>
        <meta name="robots" content="noindex" />
      </Head>
      <main className="container margin-vert--lg">
        <h1>Search the docs</h1>
        <BrowserOnly>{() => <SearchPanel initialQuery={query} onQueryChange={setQuery} />}</BrowserOnly>
      </main>
    </Layout>
  );
}
