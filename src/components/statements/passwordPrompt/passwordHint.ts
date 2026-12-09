/**
 * The bank's own statement-password rule, read from its email (gap F23), so
 * the prompt can say it next to the field instead of leaving the user to find
 * it in the message. Only quotes the email; never guesses a password.
 */

/** Words that make a sentence about the password a rule, not a warning. */
const RULE =
  /\b(letters?|digits?|characters?|DDMM|DD\/?MM|date of birth|DOB|birth ?date|PAN|mobile number|customer id|upper ?case|lower ?case|capital|combination)\b/i;

/** Email text with tags turned into spaces, so blocks don't run together. */
function textOf(html: string): string {
  const doc = new DOMParser().parseFromString(html.replace(/</g, ' <'), 'text/html');
  return doc.body.textContent ?? '';
}

/** The first sentence in the email that states how the password is made, or null. */
export function passwordHint(email: { html?: string; snippet?: string } | null): string | null {
  if (!email) return null;
  const text = (email.html ? textOf(email.html) : (email.snippet ?? '')).replace(/\s+/g, ' ');
  const sentence = text
    .split(/(?<=[.!?])\s+/)
    .find((s) => /password/i.test(s) && RULE.test(s) && s.length <= 400);
  return sentence?.trim() ?? null;
}
