//! Deterministic benchmark corpora shared across Artemis crates.
//!
//! Each milestone extends this module with representative workloads:
//! - Milestone 1: [`dataloader`] key distributions (unique, duplicated, Zipf, nested levels)
//! - Milestone 2+: [`graphql`] SDL schemas (small, medium, large) and executable queries

/// Minimal deterministic `SplitMix64` PRNG so benchmark corpora are reproducible
/// without pulling in external RNG crates.
#[derive(Debug, Clone)]
pub struct DeterministicRng {
    state: u64,
}

impl DeterministicRng {
    /// Create a new PRNG with a fixed seed.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Generate the next `u64`.
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Generate a uniform `f64` in `[0.0, 1.0)`.
    #[allow(clippy::cast_precision_loss)]
    pub fn next_f64(&mut self) -> f64 {
        // Use the top 53 bits for an exact IEEE-754 mantissa.
        (self.next_u64() >> 11) as f64 * (1.0 / ((1u64 << 53) as f64))
    }
}

/// Key distributions for benchmarking `artemis-dataloader`.
pub mod dataloader {
    use super::DeterministicRng;

    /// Generate `count` distinct sequential keys `0..count`.
    pub fn unique_keys(count: usize) -> Vec<u64> {
        (0..count as u64).collect()
    }

    /// Generate `count` keys drawn uniformly from `0..unique_cardinality`.
    ///
    /// Useful for measuring deduplication and cache-hit paths under controlled
    /// duplication ratios.
    pub fn duplicated_keys(count: usize, unique_cardinality: usize, seed: u64) -> Vec<u64> {
        let cardinality = unique_cardinality.max(1) as u64;
        let mut rng = DeterministicRng::new(seed);
        (0..count).map(|_| rng.next_u64() % cardinality).collect()
    }

    /// Generate `count` keys following a discrete Zipf-like power-law distribution
    /// over `0..unique_cardinality` with skew `exponent` (e.g. `1.1`).
    ///
    /// Models realistic GraphQL fan-out where a small set of popular entities
    /// accounts for a large fraction of `load()` calls.
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    pub fn zipf_keys(
        count: usize,
        unique_cardinality: usize,
        exponent: f64,
        seed: u64,
    ) -> Vec<u64> {
        let n = unique_cardinality.max(1);
        let mut cdf = Vec::with_capacity(n);
        let mut sum = 0.0_f64;
        for rank in 1..=n {
            sum += 1.0 / (rank as f64).powf(exponent);
            cdf.push(sum);
        }
        for entry in &mut cdf {
            *entry /= sum;
        }

        let mut rng = DeterministicRng::new(seed);
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let u = rng.next_f64();
            let idx = cdf.partition_point(|&p| p < u).min(n - 1);
            out.push(idx as u64);
        }
        out
    }
}

/// Representative GraphQL SDL schemas and executable documents for benchmarking
/// `artemis-parser`, `artemis-core`, `artemis-federation`, and downstream crates.
pub mod graphql {
    use std::fmt::Write as _;

    /// Standard GraphQL introspection query (used across parser, validator, and executor benches).
    pub const INTROSPECTION_QUERY: &str = r"
query IntrospectionQuery {
  __schema {
    description
    queryType { name }
    mutationType { name }
    subscriptionType { name }
    types {
      ...FullType
    }
    directives {
      name
      description
      isRepeatable
      locations
      args(includeDeprecated: true) {
        ...InputValue
      }
    }
  }
}

fragment FullType on __Type {
  kind
  name
  description
  specifiedByURL
  isOneOf
  fields(includeDeprecated: true) {
    name
    description
    args(includeDeprecated: true) {
      ...InputValue
    }
    type {
      ...TypeRef
    }
    isDeprecated
    deprecationReason
  }
  inputFields(includeDeprecated: true) {
    ...InputValue
  }
  interfaces {
    ...TypeRef
  }
  enumValues(includeDeprecated: true) {
    name
    description
    isDeprecated
    deprecationReason
  }
  possibleTypes {
    ...TypeRef
  }
}

fragment InputValue on __InputValue {
  name
  description
  type { ...TypeRef }
  defaultValue
  isDeprecated
  deprecationReason
}

fragment TypeRef on __Type {
  kind
  name
  ofType {
    kind
    name
    ofType {
      kind
      name
      ofType {
        kind
        name
        ofType {
          kind
          name
          ofType {
            kind
            name
            ofType {
              kind
              name
              ofType {
                kind
                name
              }
            }
          }
        }
      }
    }
  }
}
";

    /// A compact, realistic e-commerce query (typical API request size).
    pub const SMALL_QUERY: &str = r"
query GetProduct($id: ID!, $currency: Currency = USD) {
  product(id: $id) {
    id
    sku
    title
    price(currency: $currency) {
      amount
      formatted
    }
    inStock
  }
}
";

    /// A deep, fragment-heavy query with aliases, directives, inline fragments,
    /// and complex input arguments.
    pub const FRAGMENT_HEAVY_QUERY: &str = r"
query OrderDashboard(
  $customerId: ID!
  $first: Int = 20
  $after: String
  $includeAudit: Boolean! = false
  $filter: OrderFilter = { statuses: [PAID, SHIPPED], minTotal: 10.5 }
) @cached(ttl: 60) {
  customer(id: $customerId) {
    ...CustomerCore
    primaryAddress: address(kind: PRIMARY) {
      ...AddressFields
    }
    orders(first: $first, after: $after, filter: $filter) {
      totalCount
      pageInfo {
        hasNextPage
        endCursor
      }
      edges {
        cursor
        node {
          ...OrderSummary
          items {
            quantity
            unitPrice { ...MoneyFields }
            product {
              ... on PhysicalProduct {
                sku
                weightGrams
                warehouse {
                  code
                  region
                }
              }
              ... on DigitalProduct {
                sku
                downloadUrl
                licenseTier
              }
            }
          }
          auditLog @include(if: $includeAudit) {
            id
            actor
            timestamp
            metadata
          }
        }
      }
    }
  }
}

fragment CustomerCore on Customer {
  id
  email
  displayName
  tier
  createdAt
}

fragment AddressFields on Address {
  line1
  line2
  city
  postalCode
  countryCode
}

fragment MoneyFields on Money {
  amount
  currency
}

fragment OrderSummary on Order {
  id
  number
  status
  subtotal { ...MoneyFields }
  tax { ...MoneyFields }
  total { ...MoneyFields }
  shippingAddress { ...AddressFields }
}
";

    /// A document containing multiple intentional syntax errors for benchmarking
    /// error-recovery paths.
    pub const ERROR_RECOVERY_DOCUMENT: &str = r"
type ValidFirst {
  id: ID!
  name: String!
}

type BrokenFields {
  badType: !String
  goodField(limit: Int = 10): [String!]!
  missingColon String!
  anotherGood: Boolean
}

query BrokenQuery($id: ID! = $badVar) {
  user(id: $id) {
    id
    brokenArg(a: )
    name
  }
}

enum BadEnum {
  ALPHA
  true
  BETA
}

type ValidLast {
  ok: Boolean!
}
";

    /// Small SDL schema (~2 KB): a realistic Apollo Federation v2 product subgraph.
    pub const SMALL_SDL: &str = r#"
extend schema
  @link(
    url: "https://specs.apollo.dev/federation/v2.7"
    import: ["@key", "@shareable", "@external", "@requires", "@provides", "@tag", "@inaccessible"]
  )

"""ISO-8601 timestamp scalar."""
scalar DateTime @specifiedBy(url: "https://scalars.graphql.org/andimarek/date-time")

enum Currency {
  USD
  EUR
  GBP
  JPY
}

interface Node {
  id: ID!
}

type Money @shareable {
  amount: Int!
  currency: Currency!
  formatted: String!
}

"""A catalog product owned by the products subgraph."""
type Product implements Node @key(fields: "id") @key(fields: "sku") {
  id: ID!
  sku: String! @tag(name: "public")
  title: String!
  description: String
  price(currency: Currency = USD): Money!
  inStock: Boolean!
  createdAt: DateTime!
}

input ProductLookup @oneOf {
  id: ID
  sku: String
}

type Query {
  product(lookup: ProductLookup!): Product
  products(limit: Int = 20, offset: Int = 0): [Product!]!
}
"#;

    /// Generate a deterministic GraphQL SDL schema with `num_domains` domain modules.
    ///
    /// Each domain contributes an object type, input filter, enum, interface
    /// implementation, federation `@key` directives, descriptions, and query fields:
    /// - `medium_sdl()` (`num_domains = 25`): ~35 KB
    /// - `large_sdl()` (`num_domains = 150`): ~215 KB
    pub fn generate_sdl(num_domains: usize) -> String {
        let mut out = String::with_capacity(num_domains * 1500 + 1024);
        out.push_str(
            r#"extend schema
  @link(
    url: "https://specs.apollo.dev/federation/v2.7"
    import: ["@key", "@shareable", "@external", "@requires", "@provides", "@tag"]
  )

scalar DateTime
scalar JSON

interface Node {
  id: ID!
  createdAt: DateTime!
  updatedAt: DateTime!
}

type PageInfo @shareable {
  hasNextPage: Boolean!
  hasPreviousPage: Boolean!
  startCursor: String
  endCursor: String
}

directive @auth(requires: [String!]! = ["USER"]) repeatable on FIELD_DEFINITION | OBJECT

"#,
        );

        for i in 0..num_domains {
            let _ = write!(
                out,
                r#""""Status lifecycle for Domain{i} records."""
enum Domain{i}Status {{
  DRAFT
  ACTIVE
  ARCHIVED
}}

input Domain{i}Filter {{
  statuses: [Domain{i}Status!] = [ACTIVE]
  search: String
  minScore: Float = 0.0
  limit: Int = 25
  includeArchived: Boolean = false
}}

input Domain{i}Lookup @oneOf {{
  id: ID
  slug: String
}}

"""Primary entity for domain module {i}."""
type Domain{i}Entity implements Node @key(fields: "id") @tag(name: "domain-{i}") {{
  id: ID!
  slug: String!
  title: String!
  summary: String
  status: Domain{i}Status!
  score: Float!
  tags(limit: Int = 10): [String!]!
  metadata: JSON
  createdAt: DateTime!
  updatedAt: DateTime!
}}

type Domain{i}Edge {{
  cursor: String!
  node: Domain{i}Entity!
}}

type Domain{i}Connection {{
  totalCount: Int!
  pageInfo: PageInfo!
  edges: [Domain{i}Edge!]!
}}

extend type Query {{
  domain{i}(lookup: Domain{i}Lookup!): Domain{i}Entity @auth(requires: ["READ"])
  domain{i}List(filter: Domain{i}Filter, after: String): Domain{i}Connection!
}}

"#,
            );
        }

        out.push_str("type Query {\n  health: Boolean!\n}\n");
        out
    }

    /// Medium-sized SDL schema (~35 KB, 25 domains / ~150 types).
    pub fn medium_sdl() -> String {
        generate_sdl(25)
    }

    /// Large SDL schema (~215 KB, 150 domains / ~900 types).
    pub fn large_sdl() -> String {
        generate_sdl(150)
    }
}
