// House date style: ordinal day, short month, and the year as '26 (owner decision 2026-12-09).
import { describe, it, expect } from 'vitest';
import { formatCustomDate } from '@/lib/formatCustomDate';

describe('formatCustomDate', () => {
  it('puts the apostrophe before the two-digit year', () => {
    expect(formatCustomDate('2026-11-30T12:00:00')).toBe("30th Nov '26");
  });

  it('keeps 11th-13th as "th" and 21st-23rd as usual', () => {
    expect(formatCustomDate('2026-02-11T12:00:00')).toBe("11th Feb '26");
    expect(formatCustomDate('2026-02-22T12:00:00')).toBe("22nd Feb '26");
    expect(formatCustomDate('2026-02-03T12:00:00')).toBe("3rd Feb '26");
  });
});
