// The options of the known packets, kept as the other lists' (useOptionsStore):
// the bots filter, as Sonarr's queue hides unknown series items, and the sort.
// The type is also that of the networks' results
import { createOptionsStore } from 'Helpers/Hooks/useOptionsStore';
import { SortDirection } from 'Helpers/Props/sortDirections';

export interface SearchOptions {
  // all, or excludeOfflineBots: XG's default, as the networks' search and Newznab
  selectedFilterKey: string;
  // all, or a type of /api/v1/packets
  type: string;
  sortKey: string;
  sortDirection: SortDirection;
}

const { useOptions, setOptions, setSort } = createOptionsStore<SearchOptions>(
  'search_options',
  () => ({
    selectedFilterKey: 'excludeOfflineBots',
    type: 'all',
    sortKey: 'name',
    sortDirection: 'ascending',
  })
);

export const useSearchOptions = useOptions;
export const setSearchOptions = setOptions;
export const setSearchSort = setSort;
