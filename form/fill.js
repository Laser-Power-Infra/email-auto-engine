// The form filler: a Chromium logged in as the engine's Smartsheet user, that enters one register row through the
// "Sales Enquiry 3" form the way staff do (the API may not fill the register's locked columns; the form may).
// Only the engine calls it, on the Docker network. Logs only what was done and what went wrong; never the password.
//
//   POST /submit {"form_url": "...", "fields": {"enquiry_date": "MM/DD/YYYY", "party": ..., "email": ..., "subject": ...,
//                 "reference_no": ..., "contact_person": ..., "contact_no": ...},
//                 "files": [{"name": "Gmail - <subject>.pdf", "type": "application/pdf", "data": "<base64>"}, ...], "dry": false}
//   The files go into the form's File Upload, so they land on the row the way staff attach them.
//   200 {"submitted": true, "said": "..."}  Submit was clicked. Also when the thank-you page was not recognised: the
//                                           engine then looks for the row, so a retry never makes a second one.
//   400 {"error": "..."}                    this row cannot go in (an empty field, a party the form does not list,
//                                           an error the form showed): left for a person.
//   503 {"error": "..."}                    login, network, a changed page: nothing was submitted, try again later.
//   "dry": true fills every field and checks it, then stops before Submit (for testing).
const http = require('http');
const { chromium } = require('playwright');

const PORT = 3000;
const EMAIL = process.env.ACCOUNT_EMAIL;
const PASSWORD = process.env.ACCOUNT_PASSWORD;
// The start of each form label (labels also carry a person's name and "*") -> the key the engine sends.
const FIELDS = [
  ['Enquiry Date', 'enquiry_date'],
  ['Party Name', 'party'],
  ['Enquiry from Email id', 'email'],
  ['Email Subject Line', 'subject'],
  ['Reference No', 'reference_no'],
  ['Enquiry From Contact Person', 'contact_person'],
  ['Enquiry From Contact No', 'contact_no'],
];

class Refused extends Error {}
const now = () => new Date().toLocaleString('sv-SE', { timeZone: 'Asia/Kolkata' }).slice(0, 16);
// Every step on the form is logged, as nobody sees the browser: what was typed, what was attached, what came back.
const say = text => console.log(`[${now()}] form: ${text}`);
const starts = text => new RegExp('^' + text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'));

let browser;
let context; // keeps the login between submits; dropped after an error, so the next try starts clean

async function login(page) {
  if (!EMAIL || !PASSWORD) throw new Error('ACCOUNT_EMAIL or ACCOUNT_PASSWORD is not set');
  await page.getByPlaceholder('name@company.com').fill(EMAIL);
  await page.getByRole('button', { name: 'Continue' }).click();
  await page.getByText('More sign-in options', { exact: true }).click();
  await page.getByText('Sign in with email and password', { exact: true }).click();
  await page.locator('input[type=password]').fill(PASSWORD);
  await page.keyboard.press('Enter');
  // shortcut: a "send me a code" step (new device) is not handled; it shows here as a failed login and the mails wait
  await page.waitForURL(url => !url.pathname.startsWith('/login'), { timeout: 30000 })
    .catch(() => { throw new Error('Smartsheet did not let the login through (a code asked, or a changed password)'); });
  say('logged in to Smartsheet');
}

async function fill(page, label, key, value) {
  // The label's "for" names the input; the accessible names are not reliable (the date's also holds its placeholder).
  const id = await page.locator('label').filter({ hasText: starts(label) }).first().getAttribute('for', { timeout: 10000 });
  const field = page.locator(`[id="${id}"]`);
  if (key === 'party') {
    // A dropdown: type to narrow the list, then pick the exact name. A name it does not list cannot be typed in.
    await field.click();
    await field.fill(value);
    const option = page.getByRole('option', { name: value, exact: true });
    if (!(await option.first().waitFor({ timeout: 10000 }).then(() => true, () => false))) throw new Refused(`the form's Party Name list has no ${JSON.stringify(value)}`);
    await option.first().click();
    await option.first().waitFor({ state: 'hidden', timeout: 10000 }).catch(() => {});
    // The pick shows next to the input, which itself is emptied: check the box around it.
    const picked = await page.locator('div', { has: field }).filter({ hasText: value }).count();
    if (!picked) throw new Error(`Party Name: ${JSON.stringify(value)} was clicked but does not show`);
    return;
  } else if (key === 'enquiry_date') {
    // A masked date box: it takes typed keys only, not a pasted value.
    await field.click();
    await page.keyboard.type(value);
    await page.keyboard.press('Escape'); // closes the date picker
  } else {
    await field.fill(value);
  }
  const got = (await field.inputValue()).trim();
  if (got !== value) throw new Error(`${label}: the form shows ${JSON.stringify(got)} instead of ${JSON.stringify(value)}`);
}

async function submit({ form_url, fields = {}, files = [], dry = false }) {
  const empty = FIELDS.filter(([, key]) => !String(fields[key] ?? '').trim()).map(([label]) => label);
  if (!form_url) throw new Refused('no form_url');
  if (empty.length) throw new Refused(`the form needs ${empty.join(', ')}`);

  if (!browser) {
    // A visible browser on the virtual screen Xvfb (Dockerfile): Smartsheet leaves its form blank in headless mode.
    browser = await chromium.launch({ headless: false });
    browser.on('disconnected', () => { browser = undefined; context = undefined; });
  }
  context ??= await browser.newContext({ viewport: { width: 1280, height: 900 } });
  const page = await context.newPage();
  try {
    say(`${dry ? 'dry run, ' : ''}${fields.reference_no} | ${fields.subject}: opening the form`);
    await page.goto(form_url, { waitUntil: 'domcontentloaded', timeout: 60000 });
    // The form page sends a logged-out browser on to the login page with a script, so wait for whichever comes.
    const button = page.getByRole('button', { name: 'Submit', exact: true });
    const loginBox = page.getByPlaceholder('name@company.com');
    await button.or(loginBox).first().waitFor({ timeout: 60000 });
    if (await loginBox.isVisible()) {
      await login(page);
      await button.waitFor({ timeout: 60000 });
    }
    if (files.length) {
      // Accents dropped from the names (Guélendeng -> Guelendeng): a print named with an "é" never showed as taken.
      // shortcut: the cause was not seen (no screenshot); if an accent-free name is refused too, read /tmp/failed.png
      for (const f of files) f.name = f.name.normalize('NFD').replace(/[\u0300-\u036f]/g, '');
      await page.locator('input[type=file]').setInputFiles(files.map(f => ({ name: f.name, mimeType: f.type, buffer: Buffer.from(f.data, 'base64') })));
      // Each file shows under the box once taken; a file the form refuses (size, type) shows an error instead.
      for (const f of files) {
        if (!(await page.getByText(f.name, { exact: true }).first().waitFor({ timeout: 60000 }).then(() => true, () => false))) {
          const alerts = (await page.getByRole('alert').allInnerTexts()).map(t => t.trim()).filter(Boolean);
          throw new Refused(`the form did not take the file ${f.name}${alerts.length ? ': ' + alerts.join('; ') : ''}`);
        }
        say(`  attached ${f.name} (${Math.ceil(Buffer.byteLength(f.data, 'base64') / 1024)} KB)`);
      }
    }
    for (const [label, key] of FIELDS) {
      await fill(page, label, key, String(fields[key]).trim());
      say(`  ${label}: ${String(fields[key]).trim()}`);
    }
    if (dry) {
      await page.screenshot({ path: '/tmp/dry.png', fullPage: true }).catch(() => {});
      say('  dry run: stopped before Submit (/tmp/dry.png)');
      return { submitted: false, dry: true, files: files.length };
    }

    await button.click();
    say('  Submit clicked');
    // From here on the answer is 200 unless the form showed an error: the row may exist, so never let it be tried again.
    const gone = await page.locator('[data-client-id=form-field]').first().waitFor({ state: 'detached', timeout: 30000 }).then(() => true, () => false);
    if (!gone) {
      const alerts = (await page.getByRole('alert').allInnerTexts()).map(t => t.trim()).filter(Boolean);
      if (alerts.length) throw new Refused(`the form said: ${alerts.join('; ')}`);
    }
    const said = gone ? (await page.locator('body').innerText()).trim().replace(/\s+/g, ' ').slice(0, 200) : 'no thank-you page seen';
    await page.screenshot({ path: '/tmp/last.png', fullPage: true }).catch(() => {});
    say(`  submitted; Smartsheet showed: ${said} (/tmp/last.png)`);
    return { submitted: true, said };
  } catch (e) {
    await page.screenshot({ path: '/tmp/failed.png', fullPage: true }).catch(() => {});
    say(`  stopped at ${page.url().split('?')[0]} (/tmp/failed.png)`);
    throw e;
  } finally {
    await page.close().catch(() => {});
  }
}

let line = Promise.resolve(); // one submit at a time
http.createServer((req, res) => {
  const answer = (status, body) => { res.writeHead(status, { 'Content-Type': 'application/json' }); res.end(JSON.stringify(body)); };
  if (req.method === 'GET' && req.url === '/') return answer(200, { ok: true });
  if (req.method !== 'POST' || req.url !== '/submit') return answer(404, { error: 'POST /submit only' });
  let body = '';
  req.on('data', chunk => { body += chunk; });
  req.on('end', () => {
    line = line.then(async () => {
      try {
        answer(200, await submit(JSON.parse(body)));
      } catch (e) {
        const refused = e instanceof Refused || e instanceof SyntaxError;
        say(`${refused ? 'refused, left for a person' : 'failed, will be tried again'}: ${e.message.split('\n')[0]}`);
        if (!refused) { await context?.close().catch(() => {}); context = undefined; }
        answer(refused ? 400 : 503, { error: e.message.split('\n')[0] });
      }
    });
  });
}).listen(PORT, () => say(`listening on port ${PORT}`));
