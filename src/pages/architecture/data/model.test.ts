// @vitest-environment node
/**
 * Model-vs-code verification for the architecture explorer.
 *
 * The explorer labels its components "verified"; this suite is what makes that
 * true. It fails when the hand-written model drifts from the code: a source
 * path moves, an API symbol is renamed, a column or FK changes in a migration,
 * or the enforced license transition graph changes.
 */
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import { basename, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { DatabaseSync } from 'node:sqlite';
import { describe, expect, it } from 'vitest';
import { COUNTS } from './counts';
import { MODEL, danglingComponentIds } from './index';

const ROOT = fileURLToPath(new URL('../../../../', import.meta.url));
const MIGRATIONS = join(ROOT, 'src-tauri/migrations');

function readTree(dir: string, ext: string): string {
  return readdirSync(dir)
    .map((name) => {
      const p = join(dir, name);
      if (statSync(p).isDirectory()) return readTree(p, ext);
      return p.endsWith(ext) ? readFileSync(p, 'utf8') : '';
    })
    .join('\n');
}

const migrationFiles = readdirSync(MIGRATIONS)
  .filter((f) => f.endsWith('.sql'))
  .sort();
const sqlText = migrationFiles.map((f) => readFileSync(join(MIGRATIONS, f), 'utf8')).join('\n');
const rustText = readTree(join(ROOT, 'src-tauri/src'), '.rs');
const tsText = `${readTree(join(ROOT, 'src'), '.ts')}\n${readTree(join(ROOT, 'src'), '.tsx')}`;

/** The real schema: every migration applied in order to an in-memory DB. */
const db = new DatabaseSync(':memory:');
for (const f of migrationFiles) db.exec(readFileSync(join(MIGRATIONS, f), 'utf8'));
const columnsOf = (table: string) =>
  (db.prepare(`SELECT name FROM pragma_table_xinfo(?)`).all(table) as { name: string }[]).map(
    (r) => r.name
  );
const fkTargets = (table: string) =>
  (
    db.prepare(`SELECT "table" AS t FROM pragma_foreign_key_list(?)`).all(table) as { t: string }[]
  ).map((r) => r.t);

/** `name(` call sites in src/, excluding test files. */
const hookCalls = (name: string): number => {
  const walk = (dir: string): string[] =>
    readdirSync(dir).flatMap((f) => {
      const p = join(dir, f);
      if (statSync(p).isDirectory()) return walk(p);
      return /\.(ts|tsx)$/.test(f) && !/\.test\.tsx?$/.test(f) ? [p] : [];
    });
  const re = new RegExp(`\\b${name}\\(`, 'g');
  return walk(join(ROOT, 'src')).reduce(
    (n, f) => n + (readFileSync(f, 'utf8').match(re)?.length ?? 0),
    0
  );
};

describe('architecture model ↔ codebase', () => {
  // Audit G: every spec section a component cites exists. dinero-docs is
  // git-ignored, so this only runs where the corpus is present.
  it.skipIf(!existsSync(join(ROOT, 'dinero-docs/specs')))(
    'cites only spec sections that exist',
    () => {
      const docs = join(ROOT, 'dinero-docs/specs');
      const missing = MODEL.components.flatMap((c) =>
        (c.specRefs ?? [])
          .filter((ref) => {
            const m = ref.match(/^Doc (\d+) §([\w.]+)$/);
            if (!m) return true;
            const file = readdirSync(docs, { recursive: true, encoding: 'utf8' }).find((f) =>
              basename(f).startsWith(`${m[1]}-`)
            );
            if (!file) return true;
            const section = m[2].replace(/\./g, '\\.');
            return !new RegExp(`^#{1,6} ${section}(\\.|\\s)`, 'm').test(
              readFileSync(join(docs, file), 'utf8')
            );
          })
          .map((ref) => `${c.id}: ${ref}`)
      );
      expect(missing).toEqual([]);
    }
  );

  // Audit G: every number the section states is recomputed from the code.
  it('states counts that match the code', () => {
    const tables = (
      db
        .prepare(
          `SELECT COUNT(*) AS n FROM sqlite_master WHERE type = 'table'
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'transactions_fts%'`
        )
        .get() as { n: number }
    ).n;
    const triggers = (
      db.prepare(`SELECT COUNT(*) AS n FROM sqlite_master WHERE type = 'trigger'`).get() as {
        n: number;
      }
    ).n;
    const capabilities = JSON.parse(
      readFileSync(join(ROOT, 'src-tauri/capabilities/app-commands.json'), 'utf8')
    ) as { permissions: string[] };
    const commands = capabilities.permissions.filter((p) => p.startsWith('allow-'));
    const commandsRs = readFileSync(join(ROOT, 'src-tauri/src/commands/mod.rs'), 'utf8');
    const ungated = (commandsRs.match(/const UNGATED[\s\S]*?\n {4}\];/)?.[0].match(/\(\s*"/g) ?? [])
      .length;
    const events = (
      readFileSync(join(ROOT, 'src-tauri/src/ipc/events.rs'), 'utf8').match(/Self::\w+ => "/g) ?? []
    ).length;
    const dbFiles = readdirSync(join(ROOT, 'src-tauri/src/db')).filter((f) =>
      f.endsWith('.rs')
    ).length;

    expect({
      tables,
      migrations: migrationFiles.length,
      triggers,
      commands: commands.length,
      debugCommands: commands.filter((p) => p.startsWith('allow-debug-')).length,
      gatedCommands: commands.length - ungated,
      dbSourceFiles: dbFiles,
      appEvents: events,
      queryHooks: hookCalls('useQuery'),
      mutationHooks: hookCalls('useMutation'),
    }).toEqual(COUNTS);
  });

  it('references only known components', () => {
    expect(danglingComponentIds()).toEqual([]);
  });

  it('points every component at source files that exist', () => {
    const missing = MODEL.components.flatMap((c) =>
      c.sources.filter((s) => !existsSync(join(ROOT, s.split('::')[0]))).map((s) => `${c.id}: ${s}`)
    );
    expect(missing).toEqual([]);
  });

  it('gives every workflow step component a lane', () => {
    const offLane = MODEL.workflows.flatMap((w) =>
      w.steps.flatMap((s) =>
        s.components
          .filter((id) => !w.participants.includes(id))
          .map((id) => `${w.id}/${s.id}: ${id}`)
      )
    );
    expect(offLane).toEqual([]);
  });

  it('names only API symbols that exist in the Rust code or migrations', () => {
    const corpus = `${rustText}\n${sqlText}`;
    const unknown = MODEL.components.flatMap((c) =>
      c.apiSurface
        .flatMap((entry) => entry.split(/[\s,()·/.=]+/))
        .filter((tok) => /^[a-z][a-z0-9]*(_[a-z0-9]+)+$/.test(tok))
        .filter((tok) => !new RegExp(`\\b${tok}\\b`).test(corpus))
        .map((tok) => `${c.id}: ${tok}`)
    );
    expect(unknown).toEqual([]);
  });

  // Audit N-G6: camelCase / PascalCase names (hooks, types, events, methods)
  // must exist in the Rust or frontend code too.
  it('names only camelCase / PascalCase API symbols that exist in the code', () => {
    const corpus = `${rustText}\n${tsText}`;
    const unknown = MODEL.components.flatMap((c) =>
      c.apiSurface
        .flatMap((entry) => entry.split(/[\s,()·/.=:]+/))
        .filter((tok) => /^[A-Za-z][a-z0-9]+([A-Z][a-z0-9]*)+$/.test(tok))
        .filter((tok) => !new RegExp(`\\b${tok}\\b`).test(corpus))
        .map((tok) => `${c.id}: ${tok}`)
    );
    expect(unknown).toEqual([]);
  });

  // Audit N-G3: the Database tab draws every table the migrations create.
  it('models every table the migrations create', () => {
    const tables = (
      db
        .prepare(
          `SELECT name FROM sqlite_master WHERE type = 'table'
             AND name NOT LIKE 'sqlite_%' AND name NOT LIKE 'transactions_fts%'`
        )
        .all() as { name: string }[]
    ).map((r) => r.name);
    const modelled = new Set(MODEL.entities.map((e) => e.name));
    expect(tables.filter((t) => !modelled.has(t)).sort()).toEqual([]);
  });

  it('draws ER entities and columns that exist in the migrated schema', () => {
    const problems = MODEL.entities.flatMap((e) => {
      const cols = columnsOf(e.name);
      if (cols.length === 0) return [`${e.name}: no such table`];
      return e.columns.filter((c) => !cols.includes(c.name)).map((c) => `${e.name}.${c.name}`);
    });
    expect(problems).toEqual([]);
  });

  it('draws enforced relations only where a FOREIGN KEY exists (and logical ones only where none does)', () => {
    const name = (id: string) => MODEL.entities.find((e) => e.id === id)?.name ?? id;
    const wrong = MODEL.entityRelations.flatMap((r) => {
      const hasFk = fkTargets(name(r.to)).includes(name(r.from));
      return hasFk === !r.logical ? [] : [`${r.from} → ${r.to} (${r.logical ? 'logical' : 'FK'})`];
    });
    expect(wrong).toEqual([]);
  });

  it('draws exactly the license transitions is_legal_transition enforces', () => {
    const src = readFileSync(join(ROOT, 'src-tauri/src/licensing/state_machine.rs'), 'utf8');
    const body = src.slice(src.indexOf('fn is_legal_transition'), src.indexOf('pub fn transition'));
    const enforced = [...body.matchAll(/\((\w+),\s*(\w+)\)/g)]
      .map((m) => `${m[1]}>${m[2]}`)
      .filter((p) => !p.startsWith('from>'))
      .sort();
    const license = MODEL.stateMachines.find((m) => m.id === 'license')!;
    // Server-driven moves (apply_server_validation) are drawn too, but only the
    // local edges must match is_legal_transition.
    const drawn = license.transitions
      .filter((t) => t.from !== 'start' && !t.server)
      .map((t) => `${t.from}>${t.to}`)
      .sort();
    expect(drawn).toEqual(enforced);
  });

  it('draws exactly the historical-scan statuses the code uses', () => {
    const scanSrc = readFileSync(join(ROOT, 'src-tauri/src/ingestion/historical_scan.rs'), 'utf8');
    const live = scanSrc.slice(0, scanSrc.indexOf('#[cfg(test)]'));
    const candidates = [
      'not_started',
      'in_progress',
      'paused',
      'completed',
      'completed_with_errors',
      'failed',
      'cancelled',
    ];
    const used = candidates.filter((s) => live.includes(`"${s}"`)).sort();
    const scan = MODEL.stateMachines.find((m) => m.id === 'scan')!;
    const drawn = scan.states
      .filter((s) => !s.start)
      .map((s) => s.id)
      .sort();
    expect(drawn).toEqual(used);
  });
});
