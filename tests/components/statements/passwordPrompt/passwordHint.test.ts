// The bank's password rule, quoted from its email beside the field (gap F23).
import { describe, it, expect } from 'vitest';
import { passwordHint } from '@/components/statements/passwordPrompt/passwordHint';

describe('passwordHint', () => {
  it('quotes the sentence that says how the password is made', () => {
    const html =
      '<p>Dear Customer,</p><p>Your statement is attached.</p><p>To open it, use a password made of the first 4 letters of your name in capitals and your date of birth in DDMM format.</p><p>Do not share your password with anyone.</p>';
    expect(passwordHint({ html })).toBe(
      'To open it, use a password made of the first 4 letters of your name in capitals and your date of birth in DDMM format.'
    );
  });

  it('ignores a warning about the password that states no rule', () => {
    expect(passwordHint({ snippet: 'Never share your password or OTP with anyone.' })).toBeNull();
  });

  it('reads the snippet when there is no HTML, and nothing when there is no email', () => {
    expect(passwordHint({ snippet: 'The password is your PAN in upper case.' })).toBe(
      'The password is your PAN in upper case.'
    );
    expect(passwordHint(null)).toBeNull();
  });
});
