// Fills the result sections from JSON the engine writes. While a file is
// marked `placeholder`, its section shows a visible flag so fake numbers
// can't go live unnoticed.

import { barChart, lineChart, scatterChart, tableView } from "./charts.js";
import { colors, fmt } from "./format.js";

function bind(section, values) {
  for (const node of section.querySelectorAll("[data-bind]")) {
    const value = values[node.dataset.bind];
    if (value !== undefined) node.textContent = value;
  }
}

// Placeholder data and small pilot runs both get a visible badge.
function flag(section, data) {
  const badge = section.querySelector(".placeholder-flag");
  if (!badge) return;
  const text = data.placeholder ? "Placeholder data" : data.pilot ? `Pilot run: ${data.funnel?.proposed ?? "a few"} ideas` : null;
  badge.hidden = !text;
  if (text) badge.textContent = text;
}


async function load(name) {
  const res = await fetch(`data/results/${name}.json`);
  if (!res.ok) throw new Error(`${name}: ${res.status}`);
  return res.json();
}

async function honestVsNaive() {
  const section = document.querySelector('[data-result="honest-vs-naive"]');
  const data = await load("honest-vs-naive");
  flag(section, data);

  const values = {
    strategy: data.strategy.charAt(0).toLowerCase() + data.strategy.slice(1),
    instrument: data.instrument,
    from: fmt.date(data.from),
    to: fmt.date(data.to),
    initialCash: fmt.money(data.initialCash),
  };
  for (const key of ["naive", "tape", "buyHold"]) {
    const s = data.stats[key];
    if (!s) continue;
    Object.assign(values, {
      [`${key}.finalEquity`]: fmt.money(s.finalEquity),
      [`${key}.totalReturn`]: fmt.percent(s.totalReturn),
      [`${key}.sharpe`]: fmt.ratio(s.sharpe),
      [`${key}.maxDrawdown`]: fmt.percent(s.maxDrawdown),
      [`${key}.trades`]: fmt.count(s.trades),
      [`${key}.feesPaid`]: fmt.money(s.feesPaid),
    });
  }
  const tape = data.stats.tape;
  values.verdict = `The strategy's signals are the same in both runs. What changes is the cost of acting on them: ${fmt.money(tape.feesPaid)} in fees across ${fmt.count(tape.trades)} trades.`;
  if (data.stats.buyHold) {
    values.verdict += ` Simply holding for the whole period returned ${fmt.percent(data.stats.buyHold.totalReturn)}.`;
  }
  bind(section, values);
  if (data.ladder?.length) ladder(section, data);

  const host = section.querySelector("#compare-chart");
  lineChart(host, {
    x: data.dates,
    series: [
      { key: "naive", label: "Naive backtest", color: colors.naive, values: data.series.naive },
      { key: "tape", label: "tape", color: colors.tape, values: data.series.tape },
    ],
    yFormat: (v, exact) => (exact ? fmt.moneyExact(v) : fmt.money(v)),
    xFormat: (iso, long) => (long ? fmt.date(iso) : fmt.monthShort(iso)),
    ariaLabel: `Equity over time. Naive backtest ends at ${values["naive.finalEquity"]}; tape ends at ${values["tape.finalEquity"]}.`,
  });
  const monthly = data.dates
    .map((d, i) => [d, i])
    .filter(([d], i, all) => i === all.length - 1 || all[i + 1][0].slice(0, 7) !== d.slice(0, 7));
  tableView(host, {
    summary: "Show month-end equity as a table",
    columns: ["Date", "Naive backtest", "tape"],
    rows: monthly.map(([d, i]) => [fmt.date(d), fmt.money(data.series.naive[i]), fmt.money(data.series.tape[i])]),
  });
}

const LADDER_LABELS = {
  notebook: "Notebook backtest that peeks one bar ahead",
  naive: "Event-driven, but free and instant",
  latency: "+ 100 ms latency (can't show on one-minute bars)",
  tape: "+ volume limits: tape",
};

const LATENCY_NOTE =
  "The 100 ms of latency costs nothing here, and couldn't: one-minute bars don't record the price 100 ms after a bar closes, so the next bar's open stands in for it, which is where an instant order fills too.";

function ladder(section, data) {
  const container = section.querySelector("[data-ladder]");
  const rows = data.ladder.map((step) => ({
    key: step.key,
    label: LADDER_LABELS[step.key] ?? step.label,
    value: step.stats.totalReturn,
    color: step.key === "tape" ? colors.tape : step.key === "naive" ? colors.naive : colors.neutral,
    detail: [
      { label: "fees", value: fmt.money(step.stats.feesPaid) },
      ...(step.stats.trades ? [{ label: "trades", value: fmt.count(step.stats.trades) }] : []),
      ...(step.runHash ? [{ label: "run hash", value: step.runHash }] : []),
    ],
  }));
  const host = container.querySelector("#ladder-chart");
  container.hidden = false;
  const buyHold = data.stats.buyHold;
  barChart(host, {
    rows,
    format: (v) => fmt.percent(v),
    tickFormat: (v) => `${v > 0 ? "+" : v < 0 ? "−" : ""}${Math.round(Math.abs(v) * 100)}%`,
    reference: buyHold ? { value: buyHold.totalReturn, label: `Buy and hold ${fmt.percent(buyHold.totalReturn)}` } : null,
    ariaLabel: `Total return as each assumption is added: ${rows.map((r) => `${r.label} ${fmt.percent(r.value)}`).join("; ")}.`,
  });
  tableView(host, {
    summary: "Show each step as a table",
    columns: ["Step", "Return", "Fees", "Trades", "Run hash"],
    rows: data.ladder.map((step) => [
      LADDER_LABELS[step.key] ?? step.label,
      fmt.percent(step.stats.totalReturn),
      fmt.money(step.stats.feesPaid),
      step.stats.trades ? fmt.count(step.stats.trades) : "",
      step.runHash ?? "",
    ]),
  });

  // Say which step did the damage and which made no difference, from the data.
  // Latency is left to its own note, whether or not the data has a row for it.
  const steps = data.ladder.slice(1).map((step, i) => ({
    key: step.key,
    label: step.label.replace(/^\+\s*/, ""),
    before: data.ladder[i].stats.totalReturn,
    after: step.stats.totalReturn,
  }));
  const biggest = steps.reduce((a, b) => (b.before - b.after > a.before - a.after ? b : a));
  const flat = steps.filter((s) => s.key !== "latency" && Math.abs(s.after - s.before) < 0.0005);
  let note = `The biggest single change is adding ${biggest.label}, which takes the result from ${fmt.percent(biggest.before)} to ${fmt.percent(biggest.after)}.`;
  if (flat.length) {
    const names = flat.map((s) => s.label.replace(/\s*\(.*\)$/, ""));
    const list = names.length > 1 ? `${names.slice(0, -1).join(", ")} and ${names.at(-1)}` : names[0];
    note += ` Adding ${list} makes no measurable difference here.`;
  }
  note += ` ${LATENCY_NOTE}`;
  bind(container, { ladderNote: note });
}

// Knowledge cutoffs for models the lab has used, so the page can say when
// the test period is safely after anything the model could have memorised.
const MODEL_CUTOFFS = { "gpt-6-luna": "2026-05-18" };

// "10%", or "under 1%" where rounding would claim too much.
function chance(p) {
  return p < 0.01 ? "under 1%" : `${Math.round(p * 100)}%`;
}

// Says what the luck test does and doesn't show. A p-value is how often luck
// does this well, never the chance that the edge is real.
function luckNote(luck, versus) {
  const often = `By luck alone, the best of these strategies would do at least this well ${chance(luck.pValue)} of the time.`;
  const verdict =
    luck.pValue < 0.05
      ? "That's rare enough to take seriously, but the final exam is the real test."
      : "That's too often to call it an edge.";
  // The luck test asks about making money at all. In a rising market, that
  // includes strategies that did nothing but own some bitcoin.
  const beyond = versus?.beyondExposure;
  if (!beyond) return `${often} ${verdict}`;
  const market =
    beyond.pValue < 0.05
      ? `Taking out what each strategy earned just by owning bitcoin, the strongest result is still unusual: luck would match it ${chance(beyond.pValue)} of the time.`
      : `Taking out what each strategy earned just by owning bitcoin, the case is ${beyond.pValue > luck.pValue ? "weaker still" : "no stronger"}: luck would match the strongest result ${chance(beyond.pValue)} of the time.`;
  return `${often} ${verdict} ${market}`;
}

// Which attempts the luck test covers, so nothing is left out quietly.
function luckCoverage(luck, attempts, ran) {
  const text = `Of ${fmt.count(attempts)} attempts, ${fmt.count(ran)} ran and ${fmt.count(luck.trials)} count here.`;
  if (!luck.excluded) return text;
  const never = luck.neverActive ? `, including ${fmt.count(luck.neverActive)} that never traded` : "";
  return `${text} The other ${fmt.count(luck.excluded)} had a non-zero return on fewer than ${fmt.count(luck.minActiveDays)} days of training, too few to judge${never}.`;
}

async function experiment() {
  const section = document.querySelector('[data-result="experiment"]');
  const data = await load("experiment");
  flag(section, data);

  const range = (r) => `${fmt.date(r.from)} to ${fmt.date(r.to)}`;
  const cutoff = MODEL_CUTOFFS[data.model];
  const f = data.funnel;
  const values = {
    train: range(data.train),
    test: range(data.test),
    cutoffNote:
      cutoff && data.test.from > cutoff
        ? `The test period starts after the model's knowledge cutoff of ${fmt.date(cutoff)}, so it can't have memorised what happened.`
        : "",
    "funnel.proposed": fmt.count(f.proposed),
    "funnel.compiled": fmt.count(f.compiled),
    "funnel.ran": fmt.count(f.ran ?? f.compiled),
    "funnel.passedCritic": fmt.count(f.passedCritic),
    "funnel.beatBuyHold": fmt.count(f.beatBuyHold),
  };

  // Plot everything that ran if we have it; the critic may pass very little.
  const bh = data.buyHoldOutOfSampleSharpe;
  const pool = data.allStrategies ?? data.strategies.map((s) => ({ ...s, status: "passed" }));
  const plottable = pool.filter((s) => s.inSampleSharpe != null && s.outOfSampleSharpe != null);
  const unplotted = pool.filter((s) => s.status !== "runtime_failed").length - plottable.length;
  const groupOf = (s) => (s.status !== "passed" ? "rejected" : s.outOfSampleSharpe > bh ? "beat" : "lost");
  const groups = [
    { key: "beat", label: "Passed, and beat buy-and-hold on unseen data", color: colors.tape },
    { key: "lost", label: "Passed, but didn't", color: colors.naive },
    { key: "rejected", label: "Rejected by the critic", color: colors.rejected, hollow: true },
  ].filter((g) => plottable.some((s) => groupOf(s) === g.key));

  values.scatterSub =
    `Each dot is a strategy that ran. If backtests told the truth, dots would sit on the diagonal.` +
    (unplotted > 0 ? ` Not shown: ${fmt.count(unplotted)} ${unplotted === 1 ? "strategy" : "strategies"} without both scores.` : "");

  const host = section.querySelector("#experiment-chart");
  const { pinned } = scatterChart(host, {
    points: plottable.map((s) => ({ x: s.inSampleSharpe, y: s.outOfSampleSharpe, label: s.name, group: groupOf(s) })),
    groups,
    xLabel: "Sharpe ratio in training",
    yLabel: "Sharpe ratio in the final exam",
    format: fmt.ratio,
    diagonal: "Backtest told the truth",
    hline: { value: bh, label: ["Buy and hold,", fmt.period(data.test.from, data.test.to)] },
    vline:
      data.buyHoldInSampleSharpe != null
        ? { value: data.buyHoldInSampleSharpe, label: ["Buy and hold,", fmt.period(data.train.from, data.train.to)] }
        : null,
    ariaLabel: `Scatter plot of ${plottable.length} strategies. ${f.beatBuyHold} passed the critic and beat buy-and-hold on unseen data.`,
  });
  const above = plottable.filter((s) => s.outOfSampleSharpe > bh);
  values.noiseNote =
    above.length && !f.beatBuyHold
      ? `${fmt.count(above.length)} of ${fmt.count(plottable.length)} strategies scored above buy-and-hold in the final exam, but none of them had passed the critic.`
      : "";
  // One standard error, in the same units as the chart.
  const error = data.buyHoldOutOfSampleSharpeError;
  values.testNote =
    error != null
      ? `The final exam is short: ${fmt.count(data.testDays)} days. Over that time, buy-and-hold's Sharpe ratio of ${fmt.ratio(bh)} is only known to within about ±${fmt.ratio(error)} (one standard error), and each strategy's score is about as uncertain. It can expose a strategy that falls apart, but it can't tell a good one from an average one.`
      : "";
  values.criticNote =
    f.passedCritic === 0 && data.buyHoldInSampleReturn != null
      ? `The critic passed nothing, partly because of how it was asked. It wanted a strategy that beat holding bitcoin, or cut the risk for a similar return, over a period when bitcoin returned ${fmt.percent(data.buyHoldInSampleReturn)}. A strategy that is sometimes out of the market can hardly do that. The critic's instructions now ask for return beyond market exposure instead; these results are from before that change.`
      : "";
  if (pinned > 0) {
    values.scatterSub += ` ${pinned === 1 ? "One extreme result is" : `${fmt.count(pinned)} extreme results are`} pinned to the edge; hover for the real value.`;
  }
  const statusLabel = { passed: "Passed", rejected: "Rejected", runtime_failed: "Crashed" };
  tableView(host, {
    summary: "Show every strategy as a table",
    columns: ["Strategy", "Critic", "Sharpe in training", "Sharpe in final exam"],
    rows: pool.map((s) => [s.name, statusLabel[s.status] ?? "", fmt.ratio(s.inSampleSharpe), fmt.ratio(s.outOfSampleSharpe)]),
  });

  const luck = data.luck;
  if (luck) {
    section.querySelector("[data-luck]").hidden = false;
    Object.assign(values, {
      "luck.best": fmt.ratio(luck.bestInSampleSharpe),
      "luck.bestLabel": `best Sharpe ratio in training (${pool.find((s) => s.id === luck.best)?.name ?? luck.best})`,
      "luck.threshold": fmt.ratio(luck.luckyBestSharpe),
      "luck.thresholdLabel": `what the best of ${fmt.count(luck.trials)} strategies reaches by luck alone, on average`,
      "luck.pValue": luck.pValue < 0.01 ? "<1%" : chance(luck.pValue),
      "luck.note": luckNote(luck, data.versusBuyHold),
      "luck.coverage": luckCoverage(luck, data.attempts, f.ran ?? f.compiled),
    });
  }

  const meta = [];
  if (data.model) meta.push(`Agents ran on ${data.model}.`);
  if (data.spentUsd != null) meta.push(`The run cost ${fmt.moneyExact(data.spentUsd)} in API calls.`);
  if (data.stopped) meta.push(`It stopped because: ${data.stopped.charAt(0).toLowerCase()}${data.stopped.slice(1)}`);
  values.runMeta = meta.join(" ");
  bind(section, values);

  const list = section.querySelector('[data-bind-list="examples"]');
  list.replaceChildren(
    ...data.examples.map((e) => {
      const li = document.createElement("li");
      const name = document.createElement("h4");
      name.textContent = e.name;
      const idea = document.createElement("p");
      idea.textContent = e.hypothesis ?? "";
      idea.hidden = !e.hypothesis;
      const scores = document.createElement("p");
      scores.className = "notebook-scores";
      scores.textContent = `Sharpe ${fmt.ratio(e.inSampleSharpe)} in training, ${fmt.ratio(e.outOfSampleSharpe)} in the final exam`;
      const critic = document.createElement("blockquote");
      critic.textContent = e.critic;
      li.append(name, idea, scores, critic);
      return li;
    }),
  );
}

for (const task of [honestVsNaive, experiment]) {
  task().catch((err) => console.error("Failed to load results:", err));
}
