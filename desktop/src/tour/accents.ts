// The accents the wizard can speak with. Every accent is the same wizard voice,
// rendered with an ElevenLabs v3 accent tag (`npm run voice -- --accent <id>`),
// into src/assets/voice/<id>/. "american" is the original recording.
//
// The wizard picks an accent from the country of its IP address (asked once per
// launch from rove.wtf/api/geo, which reads Vercel's edge header and stores
// nothing). Offline, it falls back to the Mac's time zone, then its preferred
// languages. The picker on the wizard's screens overrides it.
export type AccentId =
  | "american" | "british" | "irish" | "australian" | "indian" | "filipino" | "indonesian"
  | "brazilian" | "spanish" | "french" | "german" | "russian" | "turkish";

export const ACCENTS: readonly { id: AccentId; label: string; tag: string | null }[] = [
  { id: "american", label: "American", tag: null },
  { id: "british", label: "British", tag: "British accent" },
  { id: "irish", label: "Irish", tag: "Irish accent" },
  { id: "australian", label: "Australian", tag: "Australian accent" },
  { id: "indian", label: "Indian", tag: "Indian accent" },
  { id: "filipino", label: "Filipino", tag: "Filipino accent" },
  { id: "indonesian", label: "Indonesian", tag: "Indonesian accent" },
  { id: "brazilian", label: "Brazilian", tag: "Brazilian Portuguese accent" },
  { id: "spanish", label: "Spanish", tag: "Spanish accent" },
  { id: "french", label: "French", tag: "French accent" },
  { id: "german", label: "German", tag: "German accent" },
  { id: "russian", label: "Russian", tag: "Russian accent" },
  { id: "turkish", label: "Turkish", tag: "Turkish accent" },
];

// IANA time zones, by accent. Zones not listed (the US, Canada and everywhere
// else) keep the original American voice.
const ZONES: readonly [RegExp, AccentId][] = [
  [/^Europe\/(London|Belfast|Guernsey|Jersey|Isle_of_Man)$|^Atlantic\/(Stanley|St_Helena)$/, "british"],
  [/^Europe\/Dublin$/, "irish"],
  [/^Australia\/|^Pacific\/(Auckland|Chatham)$/, "australian"],
  [/^Asia\/(Kolkata|Calcutta|Karachi|Dhaka|Dacca|Colombo|Kathmandu|Katmandu|Thimphu)$/, "indian"],
  [/^Asia\/Manila$/, "filipino"],
  [/^Asia\/(Jakarta|Makassar|Jayapura|Pontianak|Kuala_Lumpur|Kuching|Brunei)$/, "indonesian"],
  [/^America\/(Sao_Paulo|Fortaleza|Recife|Bahia|Belem|Manaus|Cuiaba|Porto_Velho|Boa_Vista|Rio_Branco|Araguaina|Maceio|Campo_Grande|Santarem|Noronha|Eirunepe)$|^Europe\/Lisbon$|^Atlantic\/(Azores|Madeira)$/, "brazilian"],
  [/^Europe\/Madrid$|^Africa\/Ceuta$|^Atlantic\/Canary$|^America\/(Mexico_City|Monterrey|Merida|Cancun|Chihuahua|Ciudad_Juarez|Hermosillo|Mazatlan|Tijuana|Matamoros|Ojinaga|Bahia_Banderas|Bogota|Lima|Santiago|Punta_Arenas|Caracas|Guayaquil|La_Paz|Asuncion|Montevideo|Guatemala|El_Salvador|Tegucigalpa|Managua|Costa_Rica|Panama|Havana|Santo_Domingo|Puerto_Rico|Buenos_Aires|Cordoba|Mendoza|Argentina\/.+)$/, "spanish"],
  [/^Europe\/(Paris|Brussels|Luxembourg|Monaco)$/, "french"],
  [/^Europe\/(Berlin|Vienna|Zurich|Vaduz|Busingen)$/, "german"],
  [/^Europe\/(Moscow|Minsk|Kaliningrad|Samara|Volgograd|Saratov|Ulyanovsk|Kirov|Astrakhan)$|^Asia\/(Yekaterinburg|Omsk|Novosibirsk|Barnaul|Tomsk|Novokuznetsk|Krasnoyarsk|Irkutsk|Chita|Yakutsk|Khandyga|Vladivostok|Ust-Nera|Magadan|Sakhalin|Srednekolymsk|Kamchatka|Anadyr|Almaty|Qostanay)$/, "russian"],
  [/^(Europe|Asia)\/Istanbul$/, "turkish"],
];

// Preferred languages (BCP 47), when the time zone didn't settle it.
const LANGUAGES: readonly [RegExp, AccentId][] = [
  [/^en-(GB|UK)\b/i, "british"],
  [/^en-IE\b|^ga\b/i, "irish"],
  [/^en-(AU|NZ)\b/i, "australian"],
  [/^en-IN\b|^(hi|bn|ur|ta|te|mr|gu|pa)\b/i, "indian"],
  [/^en-PH\b|^(fil|tl)\b/i, "filipino"],
  [/^(id|ms)\b/i, "indonesian"],
  [/^pt\b/i, "brazilian"],
  [/^es\b/i, "spanish"],
  [/^fr\b/i, "french"],
  [/^de\b/i, "german"],
  [/^(ru|be|kk)\b/i, "russian"],
  [/^tr\b/i, "turkish"],
];

// Countries (ISO 3166 codes, from the IP: rove.wtf/api/geo), by accent. Countries not
// listed (the US, Canada and everywhere else) keep the original American voice.
// Ukraine deliberately isn't mapped to Russian.
const COUNTRIES: Partial<Record<string, AccentId>> = {};
for (const [accent, codes] of [
  ["british", "GB IM JE GG GI FK"], ["irish", "IE"], ["australian", "AU NZ"],
  ["indian", "IN PK BD LK NP BT"], ["filipino", "PH"], ["indonesian", "ID MY BN"],
  ["brazilian", "BR PT AO MZ CV"],
  ["spanish", "ES MX AR CO CL PE VE EC BO PY UY GT SV HN NI CR PA CU DO PR GQ"],
  ["french", "FR BE LU MC SN CI CM ML BF NE TG BJ GA CG CD MG HT"], ["german", "DE AT CH LI"],
  ["russian", "RU BY KZ KG"], ["turkish", "TR"],
] as const) for (const code of codes.split(" ")) COUNTRIES[code] = accent;

/** The accent for a country code ("GB"), or the original American voice. */
export function accentForCountry(country: string): AccentId {
  return COUNTRIES[country.toUpperCase()] ?? "american";
}

/** Which accent fits this Mac, and what decided it ("Europe/London", "pt-BR", or "default"). */
export function detectAccent(
  timeZone: string = Intl.DateTimeFormat().resolvedOptions().timeZone ?? "",
  languages: readonly string[] = typeof navigator === "undefined" ? [] : navigator.languages ?? [navigator.language],
): { id: AccentId; from: string } {
  for (const [re, id] of ZONES) if (re.test(timeZone)) return { id, from: timeZone };
  for (const lang of languages) for (const [re, id] of LANGUAGES) if (re.test(lang)) return { id, from: lang };
  return { id: "american", from: "default" };
}
