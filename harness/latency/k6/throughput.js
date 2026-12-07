import http from "k6/http";
import { check } from "k6";
import { Rate } from "k6/metrics";

const endpoint = __ENV.GATEWAY_ENDPOINT || "http://127.0.0.1:4000/graphql";
const mode = __ENV.MODE || "constant";
const isConstant = mode === "constant";
const vus = __ENV.BENCH_VUS
  ? parseInt(__ENV.BENCH_VUS, 10)
  : isConstant
    ? 50
    : 500;
const duration = __ENV.BENCH_OVER_TIME || "60s";

const successRate = new Rate("success_rate");

const summaryTrendStats = [
  "avg",
  "min",
  "med",
  "max",
  "p(90)",
  "p(95)",
  "p(99)",
  "p(99.9)",
];

export const options = isConstant
  ? {
      duration,
      vus,
      summaryTrendStats,
    }
  : {
      scenarios: {
        stress: {
          executor: "ramping-vus",
          startVUs: 0,
          stages: [
            { duration: "10s", target: 50 },
            { duration: "40s", target: vus },
            { duration: "10s", target: 50 },
          ],
          gracefulRampDown: "1s",
          gracefulStop: "0s",
        },
      },
      summaryTrendStats,
    };

const graphqlRequest = {
  payload: JSON.stringify({
    query: `fragment User on User {
      id
      username
      name
    }

    fragment Review on Review {
      id
      body
    }

    fragment Product on Product {
      inStock
      name
      price
      shippingEstimate
      upc
      weight
    }

    query TestQuery {
      users {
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
      topProducts {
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
  }),
  params: {
    headers: {
      "Content-Type": "application/json",
    },
  },
};

let validatedOnce = false;
let printedError = false;

function sendGraphQLRequest() {
  return http.post(endpoint, graphqlRequest.payload, graphqlRequest.params);
}

function validateResponse(json) {
  if (!json || !json.data) {
    return false;
  }
  const { users, topProducts } = json.data;
  if (!Array.isArray(users) || users.length !== 6) {
    return false;
  }
  if (!Array.isArray(topProducts) || topProducts.length !== 5) {
    return false;
  }
  const firstUser = users[0];
  if (
    !firstUser ||
    firstUser.id !== "1" ||
    firstUser.username !== "urigo" ||
    !Array.isArray(firstUser.reviews) ||
    firstUser.reviews.length !== 2
  ) {
    return false;
  }
  const firstProduct = firstUser.reviews[0] && firstUser.reviews[0].product;
  if (
    !firstProduct ||
    firstProduct.upc !== "1" ||
    firstProduct.name !== "Table" ||
    firstProduct.price !== 899 ||
    firstProduct.inStock !== true ||
    !("shippingEstimate" in firstProduct)
  ) {
    return false;
  }
  const topFirst = topProducts[0];
  if (
    !topFirst ||
    topFirst.upc !== "1" ||
    !Array.isArray(topFirst.reviews) ||
    topFirst.reviews.length !== 4
  ) {
    return false;
  }
  const nestedAuthor = topFirst.reviews[0] && topFirst.reviews[0].author;
  if (
    !nestedAuthor ||
    nestedAuthor.id !== "1" ||
    nestedAuthor.name !== "Uri Goldshtein" ||
    !Array.isArray(nestedAuthor.reviews) ||
    nestedAuthor.reviews.length !== 2
  ) {
    return false;
  }
  return true;
}

export function setup() {
  for (let i = 0; i < Math.min(vus * 2, 100); i++) {
    sendGraphQLRequest();
  }
}

export default function () {
  const res = sendGraphQLRequest();
  const ok = check(res, {
    "response code was 200": (r) => r.status == 200,
    "no graphql errors": (r) => {
      const hasErrors = !r.body || r.body.includes(`"errors"`);
      if (hasErrors && !printedError) {
        printedError = true;
        console.log(`Sample GraphQL error (${r.status}): ${r.body}`);
      }
      return !hasErrors;
    },
    "valid response structure": (r) => {
      if (validatedOnce) {
        return true;
      }
      validatedOnce = true;
      const valid = validateResponse(r.json());
      if (!valid) {
        console.log(`Invalid response structure sample: ${r.body}`);
      }
      return valid;
    },
  });

  successRate.add(ok);
}

export function handleSummary(data) {
  const out = {};
  if (__ENV.SUMMARY_PATH) {
    out[`${__ENV.SUMMARY_PATH}/k6_summary.json`] = JSON.stringify(
      Object.assign(data, { vus, duration, mode })
    );
  }
  return out;
}
