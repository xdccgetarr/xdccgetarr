// What the networks answered (their bots' search commands and xdcc.eu), as
// Sonarr's interactive search shows an indexer search: sorted and filtered here,
// in the order XG sends until a column is picked.
import React, { useMemo, useState } from 'react';
import { useGrabRelease, usePacketStates, useReleases } from 'Api/hooks';
import { PacketState, Release } from 'Api/types';
import Alert from 'Components/Alert';
import TextInput from 'Components/Form/TextInput';
import LoadingIndicator from 'Components/Loading/LoadingIndicator';
import Column from 'Components/Table/Column';
import Table from 'Components/Table/Table';
import TableBody from 'Components/Table/TableBody';
import { applySort } from 'Helpers/Hooks/useOptionsStore';
import { kinds } from 'Helpers/Props';
import { SortDirection } from 'Helpers/Props/sortDirections';
import { InputChanged } from 'typings/inputs';
import sortByValue, { SortValues } from 'Utilities/Array/sortByValue';
import { ReleaseView, useLastSearch, useLastSearchActions } from './lastSearch';
import ReleaseActions from './ReleaseActions';
import { NoResults, ResultsLabel, SearchError, typeLabel } from './SearchStates';
import SearchResultRow from './SearchResultRow';
import { useSearchOptions } from './searchOptionsStore';
import styles from './SearchPage.module.css';

const releaseColumns: Column[] = [
  { name: 'title', label: 'Release', isSortable: true, isVisible: true },
  { name: 'age', label: 'Age', isSortable: true, isVisible: true },
  { name: 'size', label: 'Size', isSortable: true, isVisible: true },
  { name: 'actions', label: '', isVisible: true },
];

// as Sonarr's SORT_PREDICATES; an age XG does not know goes last
const SORT_VALUES: SortValues<Release> = {
  title: (release) => release.title,
  age: (release) => release.age ?? Number.MAX_SAFE_INTEGER,
  size: (release) => release.size,
};

function ReleaseRow({ release, state }: { release: Release; state?: PacketState }) {
  const grab = useGrabRelease();

  return (
    <SearchResultRow
      title={release.title}
      botName={release.botName}
      packetId={release.packetId}
      channelName={release.channelName}
      serverName={release.serverName}
      age={release.age}
      size={release.size}
      error={grab.error?.message}
      actions={
        <ReleaseActions
          title={release.title}
          guid={release.guid}
          state={state}
          grab={grab}
        />
      }
    />
  );
}

interface NetworkResultsProps {
  term: string;
}

function NetworkResults({ term }: NetworkResultsProps) {
  const { data, error, isFetching, isPaused } = useReleases(term);
  // of all of them: a filter or a sort asks nothing
  const { data: states } = usePacketStates(
    useMemo(() => (data ?? []).map(({ guid, title, size }) => ({ guid, title, size })), [data])
  );
  const { type } = useSearchOptions();
  const lastSearch = useLastSearch();
  const { keepView } = useLastSearchActions();
  // as it was left, when this is the last search again
  const [view, setView] = useState<ReleaseView>(
    () => (lastSearch?.term === term && lastSearch.view) || { filter: '', sortDirection: 'ascending' }
  );
  const { filter, sortKey, sortDirection } = view;

  const ofType = useMemo(
    () => (data ?? []).filter((release) => type === 'all' || release.types.includes(type)),
    [data, type]
  );

  // Sonarr's Filter releases by title, on what the sort left
  const releases = useMemo(() => {
    const sorted = sortByValue(ofType, SORT_VALUES, sortKey, sortDirection);
    const trimmedFilter = filter.trim().toLowerCase();

    return trimmedFilter
      ? sorted.filter((release) => release.title.toLowerCase().includes(trimmedFilter))
      : sorted;
  }, [ofType, sortKey, sortDirection, filter]);

  const changeView = (change: Partial<ReleaseView>) => {
    const changed = { ...view, ...change };

    setView(changed);
    keepView(changed);
  };

  const handleSortPress = (key: string, direction?: SortDirection) =>
    changeView(applySort({ sortKey, sortDirection }, key, direction));

  const handleFilterChange = ({ value }: InputChanged<string>) => changeView({ filter: value });

  // the first answer, or waiting to ask: TanStack pauses a query while the browser
  // says it is offline. Asking again keeps the rows, and their grab buttons
  if (isPaused || (isFetching && !data)) {
    return <LoadingIndicator />;
  }

  if (error && !data) {
    return <SearchError error={error} />;
  }

  // a link or a reload with ?mode=networks: the networks wait for Search
  if (!data) {
    return (
      <div className={styles.emptyState}>
        <div className={styles.emptyBody}>Press Search to look on the networks.</div>
      </div>
    );
  }

  // asking again failed: the last answer stays under it
  const errorAlert = error ? (
    <div className={styles.resultsError}>
      <Alert kind={kinds.DANGER}>{error.message}</Alert>
    </div>
  ) : null;

  if (data.length === 0) {
    return (
      <>
        {errorAlert}
        <NoResults term={term}>No bot on the networks has it.</NoResults>
      </>
    );
  }

  return (
    <div className={styles.searchResults}>
      {errorAlert}

      <div className={styles.resultsBar}>
        <ResultsLabel count={releases.length} />

        <div className={styles.filterInput}>
          <TextInput
            name="releaseFilter"
            value={filter}
            placeholder="Filter releases by title"
            aria-label="Filter releases by title"
            onChange={handleFilterChange}
          />
        </div>
      </div>

      {releases.length === 0 ? (
        <Alert kind={kinds.WARNING}>
          {ofType.length === 0
            ? `The type ${typeLabel(type)} hides all results.`
            : 'All results are hidden by the applied filter'}
        </Alert>
      ) : (
        <Table
          columns={releaseColumns}
          sortKey={sortKey}
          sortDirection={sortDirection}
          onSortPress={handleSortPress}
        >
          <TableBody>
            {releases.map((release) => (
              <ReleaseRow key={release.guid} release={release} state={states?.[release.guid]} />
            ))}
          </TableBody>
        </Table>
      )}

      {releases.length > 0 && releases.length !== data.length ? (
        <div className={styles.filteredMessage}>Some results are hidden by the applied filter</div>
      ) : null}
    </div>
  );
}

export default NetworkResults;
