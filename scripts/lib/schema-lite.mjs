// Minimal JSON Schema (draft 2020-12 subset) validator sufficient for AxIom schemas.
// Supports: boolean schemas, $ref (#/$defs/...), type, const, enum, properties, required,
// additionalProperties, items, oneOf, anyOf, allOf, minimum, maximum, minItems, maxItems.
export function validateSchema(schema, instance) {
  const root = schema;
  const resolveRef = (ref) => {
    if (!ref.startsWith('#/')) throw new Error(`unsupported $ref ${ref}`);
    let cur = root;
    for (const part of ref.slice(2).split('/')) {
      const key = part.replace(/~1/g, '/').replace(/~0/g, '~');
      cur = cur && cur[key];
    }
    if (cur === undefined) throw new Error(`unresolved $ref ${ref}`);
    return cur;
  };
  const typeOf = (v) => {
    if (v === null) return 'null';
    if (Array.isArray(v)) return 'array';
    if (typeof v === 'number') return Number.isInteger(v) ? 'integer' : 'number';
    return typeof v;
  };
  const walk = (s, v, path) => {
    if (s === true) return null;
    if (s === false) return `${path}: false schema`;
    if (typeof s !== 'object' || s === null) return null;
    if (s.$ref) return walk(resolveRef(s.$ref), v, path);
    if (Array.isArray(s.type)) {
      const actual = typeOf(v);
      const ok = s.type.some((t) => t === actual || (t === 'number' && actual === 'integer'));
      if (!ok) return `${path}: expected type ${s.type.join('|')}, got ${actual}`;
    } else if (typeof s.type === 'string') {
      const actual = typeOf(v);
      const ok = s.type === actual || (s.type === 'number' && actual === 'integer');
      if (!ok) return `${path}: expected ${s.type}, got ${actual}`;
    }
    if (Object.prototype.hasOwnProperty.call(s, 'const')) {
      if (JSON.stringify(v) !== JSON.stringify(s.const)) return `${path}: expected const ${JSON.stringify(s.const)}`;
    }
    if (Array.isArray(s.enum)) {
      if (!s.enum.some((x) => JSON.stringify(x) === JSON.stringify(v))) return `${path}: not in enum`;
    }
    if (typeof v === 'number') {
      if (typeof s.minimum === 'number' && v < s.minimum) return `${path}: below minimum ${s.minimum}`;
      if (typeof s.maximum === 'number' && v > s.maximum) return `${path}: above maximum ${s.maximum}`;
    }
    if (Array.isArray(v)) {
      if (typeof s.minItems === 'number' && v.length < s.minItems) return `${path}: fewer than ${s.minItems} items`;
      if (typeof s.maxItems === 'number' && v.length > s.maxItems) return `${path}: more than ${s.maxItems} items`;
      if (s.items !== undefined) {
        for (let i = 0; i < v.length; i += 1) {
          const e = walk(s.items, v[i], `${path}[${i}]`);
          if (e) return e;
        }
      }
    }
    if (v && typeof v === 'object' && !Array.isArray(v)) {
      if (Array.isArray(s.required)) {
        for (const key of s.required) {
          if (!Object.prototype.hasOwnProperty.call(v, key)) return `${path}: missing required ${key}`;
        }
      }
      const props = s.properties || {};
      for (const [key, val] of Object.entries(v)) {
        if (Object.prototype.hasOwnProperty.call(props, key)) {
          const e = walk(props[key], val, `${path}.${key}`);
          if (e) return e;
        } else if (s.additionalProperties === false) {
          return `${path}: unexpected additional property ${key}`;
        } else if (s.additionalProperties && typeof s.additionalProperties === 'object') {
          const e = walk(s.additionalProperties, val, `${path}.${key}`);
          if (e) return e;
        }
      }
    }
    if (Array.isArray(s.allOf)) {
      for (const sub of s.allOf) { const e = walk(sub, v, path); if (e) return e; }
    }
    if (Array.isArray(s.anyOf)) {
      if (!s.anyOf.some((sub) => walk(sub, v, path) === null)) return `${path}: no anyOf branch matched`;
    }
    if (Array.isArray(s.oneOf)) {
      let matched = 0;
      for (const sub of s.oneOf) if (walk(sub, v, path) === null) matched += 1;
      if (matched !== 1) return `${path}: expected exactly one oneOf branch, matched ${matched}`;
    }
    return null;
  };
  return walk(schema, instance, '$');
}
