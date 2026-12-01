#!/usr/bin/env node
// Renders the wizard's lines (src/tour/lines.ts) to MP3 with ElevenLabs.
//
//   npm run voice                              render new or changed lines
//   npm run voice -- --all                     render everything again
//   npm run voice -- --accent british,indian   the same lines in those accents (src/tour/accents.ts)
//   npm run voice -- --accent all              every accent, one pack after another
//
// An accent is the same voice with an eleven_v3 accent tag in front of every
// line, rendered into src/assets/voice/<accent>/ (64 kbps, to keep the app
// small). The app only uses an accent once all of its lines exist.
//
// The API key is read from ELEVENLABS_API_KEY, or from the macOS Keychain
// (`security add-generic-password -a rove -s elevenlabs-api-key -w <key>`).
// It is never written to the repository or shipped in the app.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const VOICE_ID = "BBfN7Spa3cqLPH1xAS22";
const MODEL = "eleven_v3";
const SETTINGS = { stability: 0.5, similarity_boost: 0.75, use_speaker_boost: true };
const CONCURRENCY = 4;

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const voiceDir = join(root, "src/assets/voice");
const all = process.argv.includes("--all");
const accentArg = process.argv.includes("--accent") ? process.argv[process.argv.indexOf("--accent") + 1] : null;

function apiKey() {
  if (process.env.ELEVENLABS_API_KEY) return process.env.ELEVENLABS_API_KEY.trim();
  try {
    return execFileSync("security", ["find-generic-password", "-a", "rove", "-s", "elevenlabs-api-key", "-w"], { encoding: "utf8" }).trim();
  } catch {
    console.error("No ElevenLabs key: set ELEVENLABS_API_KEY or add it to the Keychain (see the top of this file).");
    process.exit(1);
  }
}

const { VOICE } = await import(join(root, "src/tour/lines.ts"));
const { ACCENTS } = await import(join(root, "src/tour/accents.ts"));
const key = apiKey();

// What to render: the original voice, or the named accents in the order given.
let sets = [{ id: null, dir: voiceDir, tag: null, format: "mp3_44100_128" }];
if (accentArg) {
  const wanted = accentArg === "all" ? ACCENTS.filter((a) => a.tag).map((a) => a.id) : accentArg.split(",").map((s) => s.trim());
  sets = wanted.map((id) => {
    const accent = ACCENTS.find((a) => a.id === id);
    if (!accent?.tag) {
      console.error(`Unknown accent "${id}". Accents: ${ACCENTS.filter((a) => a.tag).map((a) => a.id).join(", ")}`);
      process.exit(1);
    }
    return { id, dir: join(voiceDir, id), tag: accent.tag, format: "mp3_44100_64" };
  });
}

async function renderSet({ id: accent, dir, tag, format }) {
  mkdirSync(dir, { recursive: true });
  const manifestPath = join(dir, "manifest.json");
  const manifest = existsSync(manifestPath) ? JSON.parse(readFileSync(manifestPath, "utf8")) : {};
  const spoken = (text) => (tag ? `[${tag}] ${text}` : text);
  const hashOf = (text) => createHash("sha1").update(`${VOICE_ID}\n${MODEL}\n${JSON.stringify(SETTINGS)}\n${format}\n${spoken(text)}`).digest("hex").slice(0, 16);
  // The original set was hashed before formats existed; keep its hashes valid.
  const hashFor = (text) => (tag ? hashOf(text) : createHash("sha1").update(`${VOICE_ID}\n${MODEL}\n${JSON.stringify(SETTINGS)}\n${text}`).digest("hex").slice(0, 16));
  const todo = Object.entries(VOICE).filter(([id, text]) => all || manifest[id] !== hashFor(text) || !existsSync(join(dir, `${id}.mp3`)));
  const label = accent ?? "original";
  console.log(`${label}: ${Object.keys(VOICE).length} lines, ${todo.length} to render`);
  let credits = 0;

  async function render(id, text) {
    for (let attempt = 1; ; attempt++) {
      const res = await fetch(`https://api.elevenlabs.io/v1/text-to-speech/${VOICE_ID}?output_format=${format}`, {
        method: "POST",
        headers: { "xi-api-key": key, "Content-Type": "application/json", Accept: "audio/mpeg" },
        body: JSON.stringify({ text: spoken(text), model_id: MODEL, voice_settings: SETTINGS }),
      });
      if (res.ok) {
        writeFileSync(join(dir, `${id}.mp3`), Buffer.from(await res.arrayBuffer()));
        credits += Number(res.headers.get("character-cost") || 0);
        manifest[id] = hashFor(text);
        return;
      }
      const detail = (await res.text()).slice(0, 200);
      if ((res.status === 429 || res.status >= 500) && attempt < 5) {
        await new Promise((r) => setTimeout(r, 1500 * attempt));
        continue;
      }
      throw new Error(`${id}: HTTP ${res.status} ${detail}`);
    }
  }

  let done = 0;
  const failed = [];
  const queue = [...todo];
  await Promise.all(Array.from({ length: CONCURRENCY }, async () => {
    for (let next = queue.shift(); next; next = queue.shift()) {
      const [id, text] = next;
      try {
        await render(id, text);
        done++;
        process.stdout.write(`\r  rendered ${done}/${todo.length}`);
      } catch (e) {
        failed.push(e.message);
        if (/quota|credits|401|402/i.test(e.message)) queue.length = 0;   // out of credits: stop this set
      }
    }
  }));
  if (todo.length) process.stdout.write("\n");

  // Drop audio for lines that no longer exist.
  for (const file of readdirSync(dir)) {
    const id = file.replace(/\.mp3$/, "");
    if (file.endsWith(".mp3") && !(id in VOICE)) {
      unlinkSync(join(dir, file));
      delete manifest[id];
    }
  }
  writeFileSync(manifestPath, `${JSON.stringify(Object.fromEntries(Object.entries(manifest).sort()), null, 2)}\n`);
  if (todo.length) console.log(`  ${credits} credits`);
  return failed;
}

const failed = [];
for (const set of sets) {
  const f = await renderSet(set);
  failed.push(...f);
  if (f.some((m) => /quota|credits|401|402/i.test(m))) {
    console.error("Out of ElevenLabs credits; stopping. Packs finished so far are complete and usable.");
    break;
  }
}
if (failed.length) {
  console.error(`${failed.length} failed:\n  ${failed.join("\n  ")}`);
  process.exit(1);
}
console.log("voice lines are up to date");
