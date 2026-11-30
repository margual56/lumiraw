/** Whether this screen can show what HDR adds, as the browser reports it: it
 *  changes when the window moves to another screen or HDR is turned on. */
const query = typeof matchMedia !== 'undefined' ? matchMedia('(dynamic-range: high)') : null;
let bright = $state(query?.matches ?? false);
query?.addEventListener('change', (e) => { bright = e.matches; });
export const hdrScreen = () => bright;
