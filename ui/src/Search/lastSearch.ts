// The last search of the Search page, which the menu's Search opens again. In the
// query cache: in memory only, and a logout drops it with the rest (useLogout)
import { skipToken, useQuery, useQueryClient } from '@tanstack/react-query';
import { useMemo } from 'react';
import { SortDirection } from 'Helpers/Props/sortDirections';

const QUERY_KEY = ['lastSearch'];

// how the networks' results were shown
export interface ReleaseView {
  filter: string;
  sortKey?: string;
  sortDirection: SortDirection;
}

interface LastSearch {
  term: string;
  // the URL's, as it was: the menu's link to the page shown adds no history entry
  search: string;
  view?: ReleaseView;
}

export function useLastSearch() {
  return useQuery<LastSearch | null>({ queryKey: QUERY_KEY, queryFn: skipToken }).data;
}

export function useLastSearchActions() {
  const queryClient = useQueryClient();

  return useMemo(() => {
    const update = (change: (last: LastSearch | null) => LastSearch | null) =>
      queryClient.setQueryData<LastSearch | null>(QUERY_KEY, (last) => change(last ?? null));

    return {
      // the same search keeps its view
      remember: (term: string, search: string) =>
        update((last) => (last?.search === search ? last : { term, search })),
      forget: () => update(() => null),
      keepView: (view: ReleaseView) => update((last) => last && { ...last, view }),
    };
  }, [queryClient]);
}
