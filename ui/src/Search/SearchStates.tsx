// The states of Sonarr's AddNewSeries.tsx around its results: the results label,
// nothing found, and the failed search. Also the types both lists are filtered by.
import React from 'react';
import { Filter } from 'Filters/Filter';
import styles from './SearchPage.module.css';

export const TYPES: Filter[] = [
  { key: 'all', label: 'All', filters: [] },
  { key: 'movies', label: 'Movies', filters: [] },
  { key: 'tv', label: 'TV', filters: [] },
  { key: 'music', label: 'Music', filters: [] },
  { key: 'audiobooks', label: 'Audiobooks', filters: [] },
  { key: 'ebooks', label: 'Ebooks', filters: [] },
  { key: 'other', label: 'Other', filters: [] },
];

export const typeLabel = (type: string) => TYPES.find(({ key }) => key === type)?.label;

// detail: what else the results match, e.g. the size of a saved search
export function ResultsLabel({ count, detail }: { count: number; detail?: string }) {
  return (
    <div className={styles.resultsLabel}>
      {`${count === 1 ? `${count} Result` : `${count} Results`}${detail ? ` · ${detail}` : ''}`}
    </div>
  );
}

export function NoResults({ term, children }: { term: string; children: React.ReactNode }) {
  return (
    <div className={styles.emptyState}>
      <div className={styles.emptyTitle}>Couldn't find any results for '{term}'</div>
      <div className={styles.emptyBody}>{children}</div>
    </div>
  );
}

export function SearchError({ error }: { error: Error | null }) {
  return (
    <div className={styles.emptyState}>
      <div className={styles.emptyTitle}>Failed to load search results, please try again.</div>
      {error ? <p className={styles.error}>{error.message}</p> : null}
    </div>
  );
}
