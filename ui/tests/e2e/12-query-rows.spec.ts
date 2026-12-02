// REQ: API-010, OBS-001 (ADR-231, GitHub issue #133) — what the query log's page does with the rows it
// holds, without a browser: a rename of an address relabels the rows that came from it, and only those
// that no device recognized by client ID was named on (a row of such a device shows the device's name
// whatever address it came from, so naming the proxy's address is no business of that row's).
import { expect, test } from '@playwright/test';
import { relabelRows, type NamedRow } from '../../src/lib/queryRows';

const row = (client: string, clientName: string | null, byClientId?: boolean): NamedRow => ({ client, clientName, ...(byClientId ? { byClientId } : {}) });

test('obs_001 a rename relabels only rows without a client ID', () => {
  const rows = [
    row('10.0.0.1', 'e2e-idphone', true),
    row('10.0.0.1', null),
    row('10.0.0.2', null),
    row('10.0.0.1', 'old-name'),
  ];
  const out = relabelRows(rows, '10.0.0.1', 'proxy');
  // The device recognized by client ID keeps its name, though its row came from the renamed address.
  expect(out[0]).toEqual({ client: '10.0.0.1', clientName: 'e2e-idphone', byClientId: true });
  // The rows of that address that no device was named on take the new name; other addresses stay.
  expect(out.map((r) => r.clientName)).toEqual(['e2e-idphone', 'proxy', null, 'proxy']);
  // The rows in hand are not changed in place.
  expect(rows[1].clientName).toBeNull();
});
