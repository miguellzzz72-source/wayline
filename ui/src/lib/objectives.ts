// REQ: API-012, OBS-016 — the service-level objectives' names, as one table (the dashboards, the wall, the
// budget view and the service-level card show them). An objective comes from the server: one the UI
// does not know shows as it is.
import { own, tk, tr } from './i18n';

const { m } = tr('objectives');
const TITLE = { availability: m('Answers that work'), latency: m('Answers that are quick') };
// The sentence under a title says what counts as a good answer. The server writes the same words for the same two
// objectives (`good_means` in crates/wayline-api/src/slo.rs): change the words in both places, so the English page
// and the API keep saying one thing.
const AVAILABLE = m("answers that aren't SERVFAIL");
const WITHIN = m('answers sent within {ms} ms');

export const objectiveTitle = (name: string): string => {
  const known = own(TITLE, name);
  return known ? tk(known) : name;
};

/** What counts as a good answer for an objective, in the page's language: the UI writes it for the two objectives it
 * knows (`availability`, and `latency` with its threshold, a plain number as the server writes it). Any other objective,
 * and a latency one with no whole-number threshold, shows the server's words (`goodMeans`) as they came. */
export const objectiveMeans = (o: { name: string; goodMeans: string; latencyMs?: number | null }): string => {
  if (o.name === 'availability') return tk(AVAILABLE);
  if (o.name === 'latency' && Number.isInteger(o.latencyMs)) return tk(WITHIN, { ms: o.latencyMs });
  return o.goodMeans;
};
