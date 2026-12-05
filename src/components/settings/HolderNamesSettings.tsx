/**
 * The account-holder name(s) as banks print them (owner decision D1): used
 * only as supporting evidence that a transfer is between the user's own
 * accounts, and kept in the local database.
 */
import { useState, useEffect } from 'react';
import { UserRound } from 'lucide-react';
import { API } from '@/lib/ipc';
import { Input } from '@/components/ui/input';
import { Button } from '@/components/ui/button';
import { Label } from '@/components/ui/label';
import { toast } from '@/hooks/use-toast';
import { getErrorToast } from '@/lib/errorMapping';

/** Edits the holder names. */
export default function HolderNamesSettings() {
  const [names, setNames] = useState('');
  const [saved, setSaved] = useState('');
  const [isLoading, setIsLoading] = useState(true);
  const [isSaving, setIsSaving] = useState(false);

  useEffect(() => {
    API.holderNames
      .get()
      .then((n) => {
        setNames(n);
        setSaved(n);
      })
      .catch((e) => {
        console.error('Failed to load holder names:', e);
        toast({ variant: 'destructive', ...getErrorToast(e, 'Could not load your name.') });
      })
      .finally(() => setIsLoading(false));
  }, []);

  const save = async () => {
    setIsSaving(true);
    try {
      await API.holderNames.set(names);
      setSaved(names);
      toast({ title: 'Name saved' });
    } catch (e) {
      console.error('Failed to save holder names:', e);
      toast({ variant: 'destructive', ...getErrorToast(e, 'Could not save your name.') });
    } finally {
      setIsSaving(false);
    }
  };

  return (
    <div className="space-y-3">
      <div className="flex items-center gap-2 mb-4">
        <UserRound className="w-5 h-5 text-emerald-ink" />
        <h3 className="text-xl font-bold text-emerald-ink">Your name as banks print it</h3>
      </div>
      <Label htmlFor="holder-names" className="text-[13px] font-semibold text-emerald-ink">
        Account-holder name(s), comma-separated (optional)
      </Label>
      <div className="flex gap-2">
        <Input
          id="holder-names"
          value={names}
          disabled={isLoading || isSaving}
          onChange={(e) => setNames(e.target.value)}
          placeholder="e.g. Priya Sharma, P Sharma"
          aria-describedby="holder-names-hint"
        />
        <Button onClick={save} disabled={isLoading || isSaving || names === saved}>
          Save
        </Button>
      </div>
      <p id="holder-names-hint" className="text-xs text-emerald-ink/85">
        Helps recognise money moving between your own accounts, such as a credit "from" your own
        name. It never hides a payment from your spending on its own, and stays on this Mac. Use at
        least first and last name.
      </p>
    </div>
  );
}
