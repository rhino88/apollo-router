import http from "k6/http";
import exec from "k6/execution";
import { check } from "k6";
import { Rate, Trend } from "k6/metrics";
import { QUERIES as LARGE_QUERIES } from "../fixtures/large/queries.js";

const scenario = __ENV.PLANNING_SCENARIO || "default";
const summaryName =
  scenario === "large" ? "k6_planning_large_summary" : "k6_planning_summary";

const endpoint = __ENV.GATEWAY_ENDPOINT || "http://127.0.0.1:4000/graphql";
const iterations = parseInt(
  __ENV.PLANNING_ITERATIONS || (scenario === "large" ? "200" : "1000"),
  10
);
const warmupIterations = parseInt(__ENV.PLANNING_WARMUP_ITERATIONS || "50", 10);
const subgraphsEndpoint = __ENV.SUBGRAPHS_ENDPOINT || "http://127.0.0.1:4200";
const traceDelayMs = parseInt(__ENV.PLAN_TRACE_DELAY_MS || "50", 10);
const traceRuns = parseInt(__ENV.PLAN_TRACE_RUNS || "3", 10);
const runNonce = Date.now().toString(36);

const productFragment = `fragment Product on Product {
  inStock
  name
  price
  shippingEstimate
  upc
  weight
}`;

const userFragment = `fragment User on User {
  id
  username
  name
}`;

const reviewFragment = `fragment Review on Review {
  id
  body
}`;

const SMALL_QUERIES = {
  simple: `query Simple__ID__ {
  top__ID__: topProducts {
    upc
    name
    price
  }
}`,

  federated: `${userFragment}

${reviewFragment}

${productFragment}

query Federated__ID__ {
  users__ID__: users {
    ...User
    reviews {
      ...Review
      product {
        ...Product
        reviews {
          ...Review
          author {
            ...User
            reviews {
              ...Review
              product {
                ...Product
              }
            }
          }
        }
      }
    }
  }
  topProducts__ID__: topProducts {
    ...Product
    reviews {
      ...Review
      author {
        ...User
        reviews {
          ...Review
          product {
            ...Product
          }
        }
      }
    }
  }
}`,

  complex: `${userFragment}

${productFragment}

query Complex__ID__ {
  a__ID__: topProducts(first: 5) {
    ...Product
    reviews {
      id
      body
      author {
        ...User
        birthday
        reviews {
          id
          product {
            ...Product
            reviews {
              id
              author {
                username
              }
            }
          }
        }
      }
    }
  }
  b__ID__: users {
    ...User
    reviews {
      id
      product {
        upc
        inStock
        shippingEstimate
        reviews {
          body
          author {
            name
            birthday
            reviews {
              product {
                name
                weight
              }
            }
          }
        }
      }
    }
  }
  c__ID__: me {
    id
    username
    reviews {
      product {
        ...Product
      }
      author {
        name
      }
    }
  }
  d__ID__: user(id: "1") {
    name
    reviews {
      product {
        shippingEstimate
        reviews {
          author {
            reviews {
              product {
                inStock
                price
              }
            }
          }
        }
      }
    }
  }
  e__ID__: topProducts(first: 2) {
    name
    inStock
    reviews {
      author {
        username
        name
        reviews {
          body
          product {
            shippingEstimate
            name
          }
        }
      }
    }
  }
  f__ID__: users {
    username
    reviews {
      author {
        birthday
      }
      product {
        price
        weight
        inStock
      }
    }
  }
}`,
};

const QUERIES = scenario === "large" ? LARGE_QUERIES : SMALL_QUERIES;
const TIERS = Object.keys(QUERIES);

const trends = {};
for (const tier of TIERS) {
  trends[tier] = {
    warm: new Trend(`planning_${tier}_warm`, true),
    cold: new Trend(`planning_${tier}_cold`, true),
    overhead: new Trend(`planning_${tier}_overhead`, true),
  };
}
const successRate = new Rate("success_rate");

const summaryTrendStats = [
  "avg",
  "min",
  "med",
  "max",
  "p(75)",
  "p(90)",
  "p(95)",
  "p(99)",
  "p(99.9)",
];

export const options = {
  scenarios: {
    planning: {
      executor: "per-vu-iterations",
      vus: 1,
      iterations,
      maxDuration: "30m",
    },
  },
  setupTimeout: "10m",
  summaryTrendStats,
};

const params = {
  headers: {
    "Content-Type": "application/json",
  },
};

function buildQuery(tier, id) {
  return QUERIES[tier].replaceAll("__ID__", id);
}

function send(tier, id) {
  const res = http.post(
    endpoint,
    JSON.stringify({ query: buildQuery(tier, id) }),
    params
  );
  const ok = check(res, {
    "response code was 200": (r) => r.status == 200,
    "no graphql errors": (r) => !!r.body && !r.body.includes(`"errors"`),
    "has data": (r) => !!r.body && r.body.includes(`"data":{`),
  });
  successRate.add(ok);
  if (!ok && __ENV.PRINT_ONCE) {
    console.log(`Request failed for ${tier} (${res.status}): ${res.body}`);
  }
  return ok ? res.timings.duration : null;
}

function tracePlan(tier) {
  let best = null;
  for (let run = 0; run < traceRuns; run++) {
    const started = http.post(
      `${subgraphsEndpoint}/_trace/start?delay_ms=${traceDelayMs}`
    );
    if (started.status !== 200) {
      return null;
    }
    const duration = send(tier, "_warm");
    const stopped = http.post(`${subgraphsEndpoint}/_trace/stop`);
    if (stopped.status !== 200) {
      return null;
    }
    if (duration === null) {
      continue;
    }

    const fetches = stopped.json().sort((a, b) => a.start - b.start);
    const depths = [];
    let depth = 0;
    for (let i = 0; i < fetches.length; i++) {
      let d = 1;
      for (let j = 0; j < i; j++) {
        if (fetches[j].end <= fetches[i].start && depths[j] + 1 > d) {
          d = depths[j] + 1;
        }
      }
      depths.push(d);
      depth = Math.max(depth, d);
    }

    const plan = {
      fetches: fetches.length,
      subgraphs: new Set(fetches.map((f) => f.subgraph)).size,
      depth,
    };
    if (best === null || plan.depth < best.depth) {
      best = plan;
    }
  }
  return best;
}

export function setup() {
  for (let i = 0; i < warmupIterations; i++) {
    for (const tier of TIERS) {
      send(tier, "_warm");
      send(tier, `_setup_${runNonce}_${i}`);
    }
  }

  const plans = {};
  for (const tier of TIERS) {
    const plan = tracePlan(tier);
    if (plan === null) {
      console.log(`Could not trace the ${tier} plan`);
      continue;
    }
    plans[tier] = plan;
  }
  return { plans };
}

export default function () {
  const iteration = exec.scenario.iterationInTest;
  const coldId = `_cold_${runNonce}_${iteration}`;

  for (const tier of TIERS) {
    let warm, cold;
    if (iteration % 2 === 0) {
      warm = send(tier, "_warm");
      cold = send(tier, coldId);
    } else {
      cold = send(tier, coldId);
      warm = send(tier, "_warm");
    }

    if (warm === null || cold === null) {
      continue;
    }

    trends[tier].warm.add(warm);
    trends[tier].cold.add(cold);
    trends[tier].overhead.add(cold - warm);
  }
}

export function handleSummary(data) {
  const payload = JSON.stringify(
    Object.assign(data, {
      tiers: TIERS,
      iterations,
      plans: (data.setup_data && data.setup_data.plans) || {},
    })
  );
  const out = {};
  if (__ENV.SUMMARY_PATH) {
    out[`${__ENV.SUMMARY_PATH}/${summaryName}.json`] = payload;
  }
  return out;
}
