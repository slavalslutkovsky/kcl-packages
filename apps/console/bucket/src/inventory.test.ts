import { describe, expect, it } from 'vitest';
import { type Bucket, filterBuckets, type Inventory, summarize } from './inventory';

const bucket = (over: Partial<Bucket>): Bucket => ({
  id: over.name ?? 'b',
  name: 'b',
  provider: 'aws',
  account: null,
  region: null,
  storageClass: null,
  created: null,
  url: null,
  consoleUrl: null,
  seenIn: ['k8s'],
  composite: null,
  recommendations: [],
  ...over,
});

const composite = (ready: boolean | null) => ({
  namespace: 'team-a',
  name: 'xr',
  ready,
  synced: true,
  mode: 'created',
  message: null,
});

const recommendation = (monthlySavings: number | null, currency: string | null = 'ILS') => ({
  id: 'r',
  recommender: 'google.storage.bucket.SoftDeleteRecommender',
  subtype: null,
  description: null,
  category: 'COST',
  priority: 'P2',
  monthlySavings,
  currency,
  consoleUrl: 'https://console.cloud.google.com/home/recommendations?project=p',
});

const buckets = [
  bucket({ name: 'assets', provider: 'aws', composite: composite(true) }),
  bucket({
    name: 'logs',
    provider: 'gcp',
    account: 'shl-observability',
    region: 'europe-west1',
    composite: composite(null),
    recommendations: [recommendation(40.5), recommendation(-3)],
  }),
  bucket({ name: 'legacy', provider: 'aws', seenIn: ['aws'] }),
  bucket({ name: 'cache', provider: 'gcp', recommendations: [recommendation(9.5), recommendation(null, null), recommendation(2, 'USD')] }),
];

describe('summarize', () => {
  it('counts health and ranks providers', () => {
    const inventory: Inventory = {
      buckets,
      sources: [
        { source: 'k8s', label: 'context kind', state: 'ok', detail: null, count: 2, millis: 4 },
        { source: 'azure', label: 'az', state: 'unavailable', detail: 'not on PATH', count: 0, millis: 0 },
      ],
    };

    const summary = summarize(inventory);

    expect(summary).toMatchObject({ total: 4, ready: 1, pending: 1, unmanaged: 2 });
    expect(summary.providers).toEqual([['aws', 2], ['gcp', 2]]);
    expect(summary.failingSources.map((s) => s.source)).toEqual(['azure']);
  });

  it('sums monthly savings per currency, leaving out changes that cost money', () => {
    const summary = summarize({ buckets, sources: [] });

    expect(summary.recommendations).toBe(5);
    expect(summary.savings).toEqual([['ILS', 50], ['USD', 2]]);
  });
});

describe('filterBuckets', () => {
  it('combines provider, health and a query over name, account, region and composite', () => {
    const all = { query: '', provider: 'all', health: 'all' } as const;

    expect(filterBuckets(buckets, { ...all, health: 'unmanaged' }).map((b) => b.name)).toEqual(['legacy', 'cache']);
    expect(filterBuckets(buckets, { ...all, provider: 'aws', health: 'ready' }).map((b) => b.name)).toEqual(['assets']);
    expect(filterBuckets(buckets, { ...all, query: 'EUROPE' }).map((b) => b.name)).toEqual(['logs']);
    expect(filterBuckets(buckets, { ...all, query: 'shl-obs' }).map((b) => b.name)).toEqual(['logs']);
    expect(filterBuckets(buckets, { ...all, query: 'team-a' })).toHaveLength(2);
  });
});
