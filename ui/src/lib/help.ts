// REQ: API-011, ADR-036 — the help glossary (docs/help/topics.json), shared with the site.
// Every "?" in the UI names a topic id; `npm run check:help` (CI) proves each id exists and
// every topic not marked `general` is used somewhere.
import data from '../../../docs/help/topics.json';
import { tr } from './i18n';

const { t } = tr('help');

/** Paths through the query flow a diagram can highlight. */
export type FlowPath = 'cache' | 'local' | 'blocked' | 'route' | 'upstream' | 'refused';

export interface Topic {
  id: string;
  title: string;
  term: string;
  summary: string;
  when: string;
  example: string;
  caution: string;
  diagram?: FlowPath;
  docs?: string;
  general?: boolean;
}

const topics = new Map<string, Topic>((data.topics as Topic[]).map((t) => [t.id, t]));

/** The topic, or a stand-in that says it's missing (the CI check keeps this from shipping). */
export function topic(id: string): Topic {
  return (
    topics.get(id) ?? {
      id,
      title: id,
      term: '',
      summary: t('No help text for this yet.'),
      when: '',
      example: '',
      caution: '',
    }
  );
}

const DOCS = 'https://github.com/miguellzzz72-source/wayline/blob/main/docs/';

/**
 * Where a topic's full documentation lives. REQ: DOC-006 (ADR-226): `docs` is an anchor of the
 * start page (docs/running.md), or `page#anchor` for a topic page (docs/running/<page>.md, for
 * example `monitoring#alerts`). The site's glossary builds the same link, and `python3
 * site/build.py --check` proves that each topic's anchor is a heading.
 */
export function docsUrl(t: Topic): string | undefined {
  if (!t.docs) return undefined;
  const at = t.docs.indexOf('#');
  return at < 0 ? `${DOCS}running.md#${t.docs}` : `${DOCS}running/${t.docs.slice(0, at)}.md#${t.docs.slice(at + 1)}`;
}
