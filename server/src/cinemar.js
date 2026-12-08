const [mode, season, episode, dubbing, done] = arguments;
const groups = () => [...document.querySelectorAll('.playlist-group')];
const options = group => [...(groups()[group]?.querySelectorAll('button') || [])].slice(1);
const label = button => button.textContent.trim();
const number = button => Number(label(button).match(/\d+/)?.[0]);
const current = group => groups()[group]?.querySelector('.playlist-title')?.textContent.trim();
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const waitFor = async (read, ms) => {
    const deadline = performance.now() + ms;
    do {
        const result = read();
        if (result) return result;
        await sleep(100);
    } while (performance.now() < deadline);
    throw new Error('player did not update');
};
const select = async (group, test) => {
    const button = options(group).find(test);
    if (!button) throw new Error('player option missing');
    const expected = label(button);
    if (current(group) === expected) return;
    if (!groups()[group].classList.contains('is-open')) {
        groups()[group].querySelector('.playlist-title').click();
    }
    if (!button.isConnected) throw new Error('player replaced the requested option');
    button.click();
    await waitFor(() => current(group) === expected, 1500);
};
const studio = name => name
    .replace(/^(?:проф\.?\s+)?дубляж\s*\((.+)\)$/iu, '$1')
    .replace(/\s+\((?:проф\.?\s+)?(?:многоголосый|двухголосый|одноголосый|дубляж)\)$/iu, '');
const key = name => name.toLowerCase().replace(/[^\p{L}\p{N}]/gu, '');
const master = after => performance.getEntriesByType('resource').findLast(entry => {
    const url = new URL(entry.name);
    return entry.startTime >= after && url.protocol === 'https:'
        && url.hostname.endsWith('.cinemap.cc') && url.pathname.endsWith('/hls.m3u8');
});
async function read() {
    await waitFor(() => location.origin === 'https://cinemar.cc' && groups().length >= 3, 9000);
    if (mode === 'seasons') return options(0).map(number).filter(Boolean);

    const moved = Number(current(0)?.match(/\d+/)?.[0]) !== season
        || Number(current(1)?.match(/\d+/)?.[0]) !== episode;
    const opened = performance.now();
    await select(0, button => number(button) === season);
    if (mode === 'tracks') {
        const list = [];
        for (const ep of options(1).map(number).filter(Boolean)) {
            await select(1, button => number(button) === ep);
            const names = options(2).map(button => studio(label(button)));
            list.push([ep, names]);
        }
        return list;
    }

    await select(1, button => number(button) === episode);
    const selectedTrack = name => key(studio(name)) === key(dubbing);
    const alreadySelected = selectedTrack(current(2) || '');
    const started = performance.now();
    await select(2, button => selectedTrack(label(button)));
    const after = alreadySelected ? (moved ? opened : 0) : started;
    const entry = await waitFor(() => master(after), 9000);
    const response = await fetch(entry.name, {signal: AbortSignal.timeout(5000)});
    if (!response.ok) throw new Error('manifest unavailable');
    return [entry.name, await response.text()];
}
read().then(done, error => done({
    error: `${error.name} (${location.protocol}, Cinemar frame: ${location.hostname === 'cinemar.cc'}, menus: ${groups().length})`,
}));
