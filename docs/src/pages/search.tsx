import React, { type ReactNode } from 'react';
import BrowserOnly from '@docusaurus/BrowserOnly';
import Head from '@docusaurus/Head';
import { useLocation } from '@docusaurus/router';
import { PageMetadata } from '@docusaurus/theme-common';
import Layout from '@theme/Layout';
import SearchPanel from '@site/src/components/Search/SearchPanel';

/** `/search?q=…` is a public address: links and browsers' saved search engines use it. */
export default function SearchPage(): ReactNode {
  const { search } = useLocation();
  return (
    <Layout>
      <PageMetadata title="Search" />
      <Head>
        <meta name="robots" content="noindex" />
      </Head>
      <main className="container margin-vert--lg">
        <h1>Search the docs</h1>
        <BrowserOnly>
          {() => <SearchPanel key={search} initialQuery={new URLSearchParams(search).get('q') ?? ''} />}
        </BrowserOnly>
      </main>
    </Layout>
  );
}
