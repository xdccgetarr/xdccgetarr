// The formats of Settings › UI › Dates, as Sonarr's UI settings hold them (moment's tokens).
// The defaults are Sonarr's but the time, on 24 hours as XG always showed it; XG's own
// (rust/src/settings.rs) are the same.
export interface DateFormats {
  shortDateFormat: string;
  longDateFormat: string;
  timeFormat: string;
  showRelativeDates: boolean;
}

export const DEFAULT_DATE_FORMATS: DateFormats = {
  shortDateFormat: 'MMM D YYYY',
  longDateFormat: 'dddd, MMMM D YYYY',
  timeFormat: 'HH:mm',
  showRelativeDates: true,
};
