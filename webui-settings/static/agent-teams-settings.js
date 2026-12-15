/* Ajustes › Agent Teams — pestaña funcional (candidato t9).
 * Contrato: PLAN.md §§3-10 + bocetos r2. APIs:
 *   GET  /api/v1/roles            (sidecar hermes-agent-teams)
 *   PUT  /api/v1/roles/{id}
 *   DELETE /api/v1/roles/{id}
 *   POST /api/v1/roles/validate
 *   GET  /health                  (políticas del daemon)
 *   GET  /api/models /api/skills /api/reasoning?provider=&model= (core WebUI)
 * Sin secretos. El override puntual vive solo en el borrador en memoria.
 */
(function () {
  'use strict';
  if (window.__HERMES_AGENT_TEAMS_SETTINGS__) return;
  window.__HERMES_AGENT_TEAMS_SETTINGS__ = true;

  var EXT_ID = 'hermes-agent-teams';
  var ROOT_ID = 'agentTeamsRoot';
  var LIVE_ID = 'agentTeamsLive';

  var ROLE_SLOTS = [
    { key: 'capitan', id: 'capitan', label: 'Capitán', baseRole: 'captain', defaultPolicy: 'coding' },
    { key: 'revisor', id: 'revisor', label: 'Revisor', baseRole: 'reviewer', defaultPolicy: 'strict-readonly' },
    { key: 'ejecutor', id: 'ejecutor', label: 'Ejecutor', baseRole: 'engineer', defaultPolicy: 'coding' },
    { key: 'planificador', id: 'planificador', label: 'Planificador', baseRole: 'planner', defaultPolicy: 'coding' }
  ];
  var READONLY_BASE = { reviewer: 1, revisor: 1, architect: 1, arquitecto: 1, auditor: 1, explorer: 1, inspector: 1 };
  var BASE_ROLE_OPTIONS = ['captain', 'reviewer', 'architect', 'auditor', 'explorer', 'engineer', 'planner', 'docs'];
  var EFFORT_LABELS = { minimal: 'Mínimo', low: 'Bajo', medium: 'Medio', high: 'Alto', xhigh: 'Muy alto', max: 'Máximo', none: 'Ninguno' };
  var DANGER_POLICIES = { deploy: 1, deployer: 1, full: 1 };
  var POLICY_SUMMARY = {
    'strict-readonly': { deny: 'write_file, patch, edit_file, delete_file, apply_patch, skill_manage, tool_call', allow: 'lectura' },
    'nube-review-readonly': { deny: 'write_file, patch, edit_file, delete_file, apply_patch, skill_manage', allow: 'lectura' },
    'readonly': { deny: 'escritura y edición', allow: 'lectura' },
    'read-only': { deny: 'escritura y edición', allow: 'lectura' },
    'read_only': { deny: 'escritura y edición', allow: 'lectura' },
    'review-readonly': { deny: 'escritura y edición', allow: 'lectura y revisión' },
    'reviewer-readonly': { deny: 'escritura y edición', allow: 'lectura y revisión' },
    'coding': { deny: 'despliegue', allow: 'lectura, escritura y comandos de código' },
    'deploy': { deny: '—', allow: 'incluye despliegue (requiere autorización expresa)' },
    'deployer': { deny: '—', allow: 'tareas de despliegue (requiere autorización expresa)' },
    'full': { deny: '—', allow: 'todas las herramientas del perfil' }
  };
  var TEAM_TEMPLATES = [
    { id: 'estandar', name: 'Estándar', desc: 'Equilibrado: revisor en solo lectura y resto hereda del capitán.' },
    { id: 'revision-codigo', name: 'Revisión de código', desc: 'Revisor estricto y ejecutor con política de código.' },
    { id: 'investigacion', name: 'Investigación', desc: 'Revisor solo lectura y planificador con el proveedor alterno si existe.' }
  ];

  var state = {
    panelLoaded: false,
    loading: false,
    refreshing: false,
    roles: [],
    rolesLoaded: false,
    rolesError: null,
    storeRevision: null,
    catalog: { providers: [], loaded: false, error: null },
    skills: { items: [], loaded: false, error: null },
    health: { policies: [], loaded: false, error: null },
    native: { loaded: false, supported: true, error: null, teams: [], linkedTeamId: null },
    reasoningCache: {},
    view: 'list',
    variant: 'A',
    overrides: {},
    inheritFlags: {},
    pendingTemplates: {},
    appliedSnapshot: null,
    appliedTeamId: null,
    appliedError: null,
    teamTemplates: [],
    teamTemplatesLoaded: false,
    teamTemplatesError: null,
    teamTemplatesRevision: null,
    teamSelectedManually: false,
    teamEditor: null,
    confirmDeleteTeamId: null,
    selectedTemplateId: 'estandar',
    lastEditorKey: null,
    editor: null,
    saving: false,
    banner: null,
    pendingFocus: null,
    listenersBound: false
  };

  /* ── utilidades ─────────────────────────────────────────────────────── */
  function esc(v) {
    return String(v == null ? '' : v).replace(/[&<>"']/g, function (c) {
      return { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c];
    });
  }
  function appBase() {
    var path = (window.location.pathname || '/').replace(/\/session\/[^/?#]+.*$/, '');
    return path.endsWith('/') ? path : path + '/';
  }
  function apiBase() {
    if (typeof window.__AGENT_TEAMS_ROLES_API_BASE__ === 'string' && window.__AGENT_TEAMS_ROLES_API_BASE__) {
      return window.__AGENT_TEAMS_ROLES_API_BASE__.replace(/\/+$/, '');
    }
    return appBase() + 'api/extensions/' + EXT_ID + '/sidecar';
  }
  function coreUrl(path) {
    return appBase() + String(path || '').replace(/^\/+/, '');
  }
  function request(url, opts) {
    opts = opts || {};
    var method = opts.method || 'GET';
    var headers = Object.assign({ 'Content-Type': 'application/json' }, opts.headers || {});
    var fetchOpts = { method: method, headers: headers, credentials: 'include', cache: opts.cache || 'no-store' };
    if (opts.body !== undefined) fetchOpts.body = JSON.stringify(opts.body);
    var controller = null;
    var timer = null;
    if (typeof AbortController !== 'undefined') {
      controller = new AbortController();
      fetchOpts.signal = controller.signal;
      timer = setTimeout(function () { try { controller.abort(); } catch (e) {} }, opts.timeoutMs || 15000);
    }
    return fetch(url, fetchOpts).then(function (res) {
      return res.text().then(function (text) {
        var data = null;
        try { data = text ? JSON.parse(text) : null; } catch (e) { data = null; }
        if (!res.ok) {
          var apiErr = data && data.error ? data.error : null;
          var msg = (apiErr && apiErr.message) || (data && data.message) || text || ('HTTP ' + res.status);
          var err = new Error(msg);
          err.status = res.status;
          err.code = (apiErr && apiErr.code) || (data && data.code) || ('http_' + res.status);
          err.payload = data;
          err.details = apiErr && apiErr.details ? apiErr.details : null;
          throw err;
        }
        return data !== null ? data : text;
      });
    }).catch(function (err) {
      if (err && err.name === 'AbortError') {
        var e = new Error('Tiempo de espera agotado al contactar la API.');
        e.code = 'timeout';
        throw e;
      }
      throw err;
    }).finally(function () { if (timer) clearTimeout(timer); });
  }

  function defaultPolicyForBase(baseRole) {
    return READONLY_BASE[String(baseRole || '').toLowerCase()] ? 'strict-readonly' : 'coding';
  }
  function effortLabel(eff) {
    if (!eff) return 'Heredar';
    return (EFFORT_LABELS[eff] || eff) + ' (' + eff + ')';
  }
  function policySummary(policy) {
    return POLICY_SUMMARY[policy] || { deny: 'según agent-teams.yaml', allow: 'según agent-teams.yaml' };
  }
  function normalizeProviderValue(v) {
    var s = String(v == null ? '' : v).trim();
    if (!s) return '';
    return s;
  }
  function normalizeModelValue(v) {
    var s = String(v == null ? '' : v).trim();
    var m = /^@[^:]+:(.+)$/.exec(s);
    return m ? m[1] : s;
  }
  function normalizeCandidate(role) {
    var out = Object.assign({}, role || {});
    out.id = String(out.id || '').trim();
    out.name = String(out.name || '').trim();
    out.baseRole = String(out.baseRole || 'engineer').trim() || 'engineer';
    out.provider = normalizeProviderValue(out.provider);
    out.model = normalizeModelValue(out.model);
    out.reasoningEffort = String(out.reasoningEffort || '').trim();
    out.executionPrompt = String(out.executionPrompt || '');
    out.skills = Array.isArray(out.skills) ? out.skills.map(function (x) { return String(x || '').trim(); }).filter(Boolean) : [];
    out.skills = out.skills.filter(function (x, i, a) { return a.indexOf(x) === i; });
    out.toolPolicy = String(out.toolPolicy || '').trim() || defaultPolicyForBase(out.baseRole);
    out.enabled = out.enabled !== false;
    delete out.origin;
    delete out.teamName;
    return out;
  }
  function sameList(a, b) {
    var aa = (a || []).slice().sort();
    var bb = (b || []).slice().sort();
    return aa.length === bb.length && aa.every(function (v, i) { return v === bb[i]; });
  }
  function sameRoleConfig(a, b) {
    if (!a || !b) return false;
    return normalizeProviderValue(a.provider) === normalizeProviderValue(b.provider) &&
      normalizeModelValue(a.model) === normalizeModelValue(b.model) &&
      String(a.reasoningEffort || '') === String(b.reasoningEffort || '') &&
      String(a.executionPrompt || '') === String(b.executionPrompt || '') &&
      sameList(a.skills || [], b.skills || []) &&
      String(a.toolPolicy || '') === String(b.toolPolicy || '');
  }

  /* ── catálogo / skills / políticas ──────────────────────────────────── */
  function extractEfforts(model) {
    if (!model || typeof model !== 'object') return null;
    var fields = ['supported_efforts', 'reasoning_efforts', 'reasoningEfforts', 'efforts', 'effort_levels'];
    for (var i = 0; i < fields.length; i++) {
      var v = model[fields[i]];
      if (Array.isArray(v)) return v.map(String);
    }
    if (model.capabilities && Array.isArray(model.capabilities.supported_efforts)) {
      return model.capabilities.supported_efforts.map(String);
    }
    return null;
  }
  function normalizeCatalog(raw) {
    var providers = [];
    var seenProvider = {};
    var groups = (raw && Array.isArray(raw.groups)) ? raw.groups : [];
    groups.forEach(function (g) {
      var pid = String((g && g.provider_id) || (g && g.provider) || '').trim();
      if (!pid) return;
      var pname = String((g && g.provider) || pid);
      var provider = seenProvider[pid];
      if (!provider) {
        provider = { id: pid, name: pname, models: [] };
        seenProvider[pid] = provider;
        providers.push(provider);
      }
      var seenModel = {};
      provider.models.forEach(function (m) { seenModel[m.id] = 1; });
      var list = [];
      if (g && Array.isArray(g.models)) list = list.concat(g.models);
      if (g && Array.isArray(g.extra_models)) list = list.concat(g.extra_models);
      list.forEach(function (m) {
        if (!m) return;
        var rawId = String(m.id || '').trim();
        if (!rawId) return;
        var id = normalizeModelValue(rawId);
        if (!id || seenModel[id]) return;
        seenModel[id] = 1;
        provider.models.push({
          id: id,
          rawId: rawId,
          label: String(m.label || id),
          provider: pid,
          providerName: pname,
          declaredEfforts: extractEfforts(m)
        });
      });
    });
    return { providers: providers };
  }
  function findCatalogModel(provider, model) {
    if (!provider || !model) return null;
    var p = null;
    state.catalog.providers.forEach(function (x) { if (x.id === provider) p = x; });
    if (!p) return null;
    var wanted = normalizeModelValue(model);
    var found = null;
    p.models.forEach(function (m) { if (m.id === wanted) found = m; });
    return found;
  }
  function modelDisplay(provider, model) {
    var m = findCatalogModel(provider, model);
    return m ? m.label : (model || '');
  }
  function getEffortOptions(provider, model) {
    if (!provider || !model) return [];
    var m = findCatalogModel(provider, model);
    if (m && m.declaredEfforts && m.declaredEfforts.length) return m.declaredEfforts.slice();
    var key = provider + '/' + model;
    var c = state.reasoningCache[key];
    if (c && c.loaded) return Array.isArray(c.supported) ? c.supported.slice() : [];
    return null;
  }
  function ensureReasoning(provider, model) {
    if (!provider || !model) return Promise.resolve([]);
    var key = provider + '/' + model;
    var cached = state.reasoningCache[key];
    if (cached && cached.loaded) return Promise.resolve(cached.supported || []);
    if (cached && cached.promise) return cached.promise;
    var m = findCatalogModel(provider, model);
    if (m && m.declaredEfforts) {
      state.reasoningCache[key] = { loaded: true, supported: m.declaredEfforts.slice() };
      return Promise.resolve(m.declaredEfforts.slice());
    }
    var url = coreUrl('/api/reasoning?provider=' + encodeURIComponent(provider) + '&model=' + encodeURIComponent(model));
    var promise = request(url, { timeoutMs: 10000 }).then(function (d) {
      var list = (d && Array.isArray(d.supported_efforts)) ? d.supported_efforts.map(String) : [];
      state.reasoningCache[key] = { loaded: true, supported: list, error: null };
      return list;
    }).catch(function (e) {
      state.reasoningCache[key] = { loaded: true, supported: [], error: e && e.message ? e.message : String(e) };
      return [];
    });
    state.reasoningCache[key] = { loaded: false, supported: [], promise: promise };
    promise.then(function () {
      if (state.view === 'editor' && state.editor && state.editor.provider === provider && state.editor.model === model) {
        refreshEditorDerived();
      }
    });
    return promise;
  }
  function skillInfo(name) {
    var found = null;
    state.skills.items.forEach(function (s) { if (s && s.name === name) found = s; });
    return found;
  }
  function isSkillValid(name) {
    var s = skillInfo(name);
    return !!(s && !s.disabled);
  }
  function hasPolicy(policy) {
    return !!policy && state.health.policies.indexOf(policy) !== -1;
  }
  function captainRoute() {
    try {
      var globalS = null;
      try { globalS = (typeof S !== 'undefined') ? S : window.S; } catch (e) { globalS = window.S; }
      var s = globalS && globalS.session;
      if (s) {
        return {
          model: s.model || '',
          provider: s.model_provider || s.provider || '',
          effort: s.reasoning_effort || '',
          sessionId: s.session_id || ''
        };
      }
    } catch (e) {}
    return null;
  }
  function captainSummary() {
    var c = captainRoute();
    if (c && (c.model || c.provider)) {
      return { model: c.model || '', provider: c.provider || '', effort: c.effort || '' };
    }
    return null;
  }

  /* ── vínculo con borrador nativo (equipo staged real) ───────────────── */
  function currentSessionId() {
    try {
      var globalS = (typeof S !== 'undefined') ? S : window.S;
      if (globalS && globalS.session && globalS.session.session_id) {
        return String(globalS.session.session_id).trim();
      }
    } catch (e) {}
    try {
      if (typeof _sessionIdFromLocation === 'function') {
        var locSid = _sessionIdFromLocation();
        if (locSid && String(locSid).trim()) return String(locSid).trim();
      }
    } catch (e) {}
    try {
      var sp = new URLSearchParams(window.location.search || '');
      var fromQuery = sp.get('session') || sp.get('session_id');
      if (fromQuery && fromQuery.trim()) return fromQuery.trim();
    } catch (e) {}
    var match = (window.location.pathname || '').match(/\/session\/([^/?#]+)/);
    if (match && match[1]) return decodeURIComponent(match[1]);
    var activeRow = document.querySelector('.session-item.active[data-session-id], [data-active-session-id]');
    if (activeRow) {
      return activeRow.getAttribute('data-session-id') || activeRow.getAttribute('data-active-session-id') || '';
    }
    return '';
  }
  function currentWorkspace() {
    try {
      var globalS = (typeof S !== 'undefined') ? S : window.S;
      var sess = globalS && globalS.session;
      var fromSession = sess && (sess.workspace || sess.cwd || sess.project_root);
      if (fromSession) return String(fromSession).trim();
      var fromGlobal = globalS && (globalS.workspace || globalS.cwd);
      if (fromGlobal) return String(fromGlobal).trim();
    } catch (e) {}
    return '';
  }
  function linkedNativeTeam() {
    if (!state.native.linkedTeamId) return null;
    var found = null;
    (state.native.teams || []).forEach(function (t) {
      if (t && t.id === state.native.linkedTeamId) found = t;
    });
    return found;
  }
  function nativeMemberFor(entry, team) {
    if (!entry || !team || !Array.isArray(team.members)) return null;
    var slot = entry.slot || null;
    var roleName = String(entry.baseRole || (slot && slot.baseRole) || '').toLowerCase();
    var aliases = [];
    if (slot) aliases.push(String(slot.id || '').toLowerCase());
    aliases.push(String(entry.id || '').toLowerCase());
    aliases.push(String(entry.label || '').toLowerCase());
    var matches = team.members.filter(function (m) {
      if (!m) return false;
      if (entry.template && m.roleTemplateId && m.roleTemplateId === entry.template.id) return true;
      var mname = String(m.name || '').toLowerCase();
      var mrole = String(m.role || '').toLowerCase();
      if (aliases.indexOf(mname) !== -1) return true;
      if (slot && mname === String(slot.key || '').toLowerCase()) return true;
      if (roleName && mrole === roleName) return true;
      if (roleName === 'reviewer' && (mrole === 'revisor' || mrole === 'reviewer')) return true;
      if (roleName === 'engineer' && (mrole === 'ejecutor' || mrole === 'engineer')) return true;
      if (roleName === 'planner' && (mrole === 'planificador' || mrole === 'planner')) return true;
      return false;
    });
    if (matches.length) return matches[0];
    return null;
  }
  function nativeOverrideCacheKey(teamId) {
    return 'atg_native_override_v1_' + String(teamId || '');
  }
  function readNativeOverrideCache(teamId) {
    try {
      var raw = window.sessionStorage && window.sessionStorage.getItem(nativeOverrideCacheKey(teamId));
      return raw ? JSON.parse(raw) : {};
    } catch (e) { return {}; }
  }
  function writeNativeOverrideCache(teamId, memberName, data) {
    try {
      if (!window.sessionStorage || !teamId || !memberName) return;
      var all = readNativeOverrideCache(teamId);
      if (data) all[memberName] = data; else delete all[memberName];
      window.sessionStorage.setItem(nativeOverrideCacheKey(teamId), JSON.stringify(all));
    } catch (e) {}
  }
  function nativeMemberIsManual(entry, member) {
    if (!member) return false;
    var hasRoute = !!(member.provider || member.model || member.reasoningEffort);
    var hasSkills = Array.isArray(member.skills) && member.skills.length > 0;
    return hasRoute || hasSkills;
  }
  function nativeDerivedRole(entry, team, member) {
    if (!member) return null;
    var base = entry.template ? normalizeCandidate(entry.template) : normalizeCandidate({
      id: entry.id,
      name: entry.label,
      baseRole: entry.baseRole,
      provider: '',
      model: '',
      reasoningEffort: '',
      executionPrompt: '',
      skills: [],
      toolPolicy: defaultPolicyForBase(entry.baseRole),
      enabled: true
    });
    var cached = readNativeOverrideCache(team.id)[member.name] || {};
    var skills = Array.isArray(member.skills) ? member.skills.slice() : [];
    if (!skills.length && cached.skills && cached.skills.length) skills = cached.skills.slice();
    var role = Object.assign({}, base, {
      id: entry.id,
      name: entry.template ? (entry.template.name || entry.id) : entry.label,
      baseRole: entry.baseRole,
      provider: normalizeProviderValue(member.provider || cached.provider || ''),
      model: normalizeModelValue(member.model || cached.model || ''),
      reasoningEffort: member.reasoningEffort || cached.reasoningEffort || '',
      executionPrompt: (cached.executionPrompt != null && (cached.provider === (member.provider || '') || !member.provider))
        ? cached.executionPrompt
        : (base.executionPrompt || ''),
      skills: skills,
      toolPolicy: member.toolPolicy || cached.toolPolicy || base.toolPolicy,
      enabled: true
    });
    delete role.revision;
    delete role.updatedAt;
    return role;
  }
  function loadNativeDrafts() {
    var params = [];
    var sid = currentSessionId();
    var ws = currentWorkspace();
    if (sid) params.push('session_id=' + encodeURIComponent(sid));
    if (ws) params.push('workspace=' + encodeURIComponent(ws));
    params.push('include_archived=0');
    return request(apiBase() + '/api/v1/state?' + params.join('&'), { timeoutMs: 8000 }).then(function (d) {
      var teams = (d && Array.isArray(d.teams)) ? d.teams : [];
      var staged = teams.filter(function (t) {
        return t && t.phase === 'staged' && !t.archived && !t.halted;
      });
      state.native.teams = staged;
      state.native.loaded = true;
      state.native.error = null;
      state.native.supported = true;
      var keep = false;
      staged.forEach(function (t) { if (t.id === state.native.linkedTeamId) keep = true; });
      if (!keep) state.native.linkedTeamId = staged.length ? staged[0].id : null;
    }).catch(function (e) {
      state.native.loaded = true;
      state.native.teams = [];
      state.native.linkedTeamId = null;
      state.native.error = { message: e && e.message ? e.message : String(e), status: e && e.status ? e.status : 0 };
      state.native.supported = !(e && (e.status === 404 || e.status === 405 || e.status === 501));
    });
  }

  /* ── carga de datos ─────────────────────────────────────────────────── */
  function loadRoles(force) {
    return request(apiBase() + '/api/v1/roles').then(function (d) {
      if (!d || d.ok === false) throw new Error('Respuesta inválida de /api/v1/roles');
      state.roles = Array.isArray(d.roles) ? d.roles : [];
      state.storeRevision = d.revision != null ? d.revision : null;
      state.rolesLoaded = true;
      state.rolesError = null;
    }).catch(function (e) {
      state.rolesError = {
        code: e && e.code ? e.code : 'roles_load_failed',
        message: e && e.message ? e.message : String(e),
        status: e && e.status ? e.status : 0
      };
    });
  }
  function loadCatalog() {
    return request(coreUrl('/api/models')).then(function (d) {
      var c = normalizeCatalog(d);
      state.catalog.providers = c.providers;
      state.catalog.loaded = true;
      state.catalog.error = null;
    }).catch(function (e) {
      state.catalog.loaded = true;
      state.catalog.error = { message: e && e.message ? e.message : String(e), status: e && e.status ? e.status : 0 };
    });
  }
  function loadSkills() {
    return request(coreUrl('/api/skills')).then(function (d) {
      var list = (d && Array.isArray(d.skills)) ? d.skills : [];
      state.skills.items = list.filter(function (s) { return s && typeof s.name === 'string'; });
      state.skills.loaded = true;
      state.skills.error = null;
    }).catch(function (e) {
      state.skills.loaded = true;
      state.skills.error = { message: e && e.message ? e.message : String(e), status: e && e.status ? e.status : 0 };
    });
  }
  function loadHealth() {
    return request(apiBase() + '/health').then(function (d) {
      state.health.policies = (d && Array.isArray(d.policies)) ? d.policies.map(String) : [];
      state.health.loaded = true;
      state.health.error = null;
    }).catch(function (e) {
      state.health.loaded = true;
      state.health.error = { message: e && e.message ? e.message : String(e), status: e && e.status ? e.status : 0 };
    });
  }
  function loadTeamTemplates() {
    return request(apiBase() + '/api/v1/team-templates').then(function (d) {
      if (!d || d.ok === false) throw new Error('Respuesta inválida de /api/v1/team-templates');
      state.teamTemplates = Array.isArray(d.teamTemplates) ? d.teamTemplates : [];
      state.teamTemplatesRevision = d.revision != null ? d.revision : null;
      state.teamTemplatesLoaded = true;
      state.teamTemplatesError = null;
      if (!state.teamSelectedManually && state.teamTemplates.length > 0) {
        state.selectedTemplateId = state.teamTemplates[0].id;
      }
    }).catch(function (e) {
      state.teamTemplatesLoaded = true;
      state.teamTemplatesError = {
        code: e && e.code ? e.code : 'team_templates_load_failed',
        message: e && e.message ? e.message : String(e),
        status: e && e.status ? e.status : 0
      };
    });
  }
  function loadAll() {
    return Promise.all([loadRoles(true), loadTeamTemplates(), loadCatalog(), loadSkills(), loadHealth(), loadNativeDrafts()]);
  }
  function loadAgentTeamsPanel(force) {
    if (state.loading) return;
    if (state.panelLoaded && !force) {
      return;
    }
    state.loading = true;
    state.rolesError = null;
    render();
    loadAll().then(function () {
      state.loading = false;
      state.panelLoaded = true;
      state.refreshing = false;
      if (state.view === 'list' && !state.banner) {
        // nada
      }
      render();
    });
  }
  function refreshAll() {
    if (state.refreshing) return;
    state.refreshing = true;
    state.reasoningCache = {};
    state.banner = { type: 'info', message: 'Actualizando catálogo, skills, políticas y roles…' };
    render();
    loadAll().then(function () {
      state.refreshing = false;
      state.panelLoaded = true;
      var errs = [];
      if (state.rolesError) errs.push('roles');
      if (state.catalog.error) errs.push('modelos');
      if (state.skills.error) errs.push('skills');
      if (state.health.error) errs.push('políticas');
      if (errs.length) {
        state.banner = { type: 'error', message: 'Actualización parcial: falló ' + errs.join(', ') + '. Revisa los avisos y reintenta.' };
      } else {
        state.banner = { type: 'ok', message: 'Catálogo, skills, políticas y roles actualizados.' };
      }
      render();
      announce(state.banner.message);
    });
  }

  /* ── modelo de roles efectivos ──────────────────────────────────────── */
  function getRoleEntries() {
    var entries = [];
    var used = {};
    ROLE_SLOTS.forEach(function (slot) {
      var tpl = null;
      state.roles.forEach(function (r) { if (r && r.id === slot.id && !tpl) tpl = r; });
      if (!tpl) {
        state.roles.forEach(function (r) {
          if (r && !used[r.id] && String(r.baseRole || '').toLowerCase() === slot.baseRole) tpl = r;
        });
      }
      if (tpl) used[tpl.id] = true;
      entries.push({
        key: 'slot:' + slot.key,
        slot: slot,
        label: slot.label,
        id: tpl ? tpl.id : slot.id,
        baseRole: (tpl && tpl.baseRole) || slot.baseRole,
        defaultPolicy: slot.defaultPolicy,
        template: tpl || null
      });
    });
    state.roles.forEach(function (r) {
      if (!r || used[r.id]) return;
      entries.push({
        key: 'tpl:' + r.id,
        slot: null,
        label: r.name || r.id,
        id: r.id,
        baseRole: r.baseRole || 'engineer',
        defaultPolicy: defaultPolicyForBase(r.baseRole),
        template: r
      });
    });
    return entries;
  }
  function getEffective(entry) {
    var nativeTeam = linkedNativeTeam();
    if (nativeTeam && entry.slot) {
      var nativeMember = nativeMemberFor(entry, nativeTeam);
      if (nativeMember && nativeMemberIsManual(entry, nativeMember)) {
        return {
          source: 'manual',
          role: nativeDerivedRole(entry, nativeTeam, nativeMember),
          originLabel: 'Excepción · Manual',
          originLong: 'Manual · override puntual (borrador nativo «' + (nativeTeam.name || nativeTeam.id) + '»)',
          originClass: 'manual',
          nativeTeamId: nativeTeam.id,
          nativeMemberName: nativeMember.name
        };
      }
      if (nativeMember && entry.template && !nativeMember.roleTemplateId) {
        return {
          source: 'captain',
          role: null,
          originLabel: 'Capitán',
          originLong: 'Capitán · sesión del capitán (borrador nativo «' + (nativeTeam.name || nativeTeam.id) + '»)',
          originClass: 'captain',
          nativeTeamId: nativeTeam.id
        };
      }
    }
    var ov = state.overrides[entry.key];
    if (ov) {
      return {
        source: 'manual',
        role: ov,
        originLabel: 'Excepción · Manual',
        originLong: 'Manual · override puntual (no persiste)',
        originClass: 'manual'
      };
    }
    if (state.inheritFlags[entry.key]) {
      return {
        source: 'captain',
        role: null,
        originLabel: 'Capitán',
        originLong: 'Capitán · sesión del capitán',
        originClass: 'captain'
      };
    }
    var pending = state.pendingTemplates[entry.key];
    if (pending) {
      return {
        source: 'team',
        role: pending.role,
        teamName: pending.teamName,
        originLabel: 'Plantilla «' + pending.teamName + '»',
        originLong: 'Plantilla «' + pending.teamName + '» (aplicada al borrador)',
        originClass: 'template'
      };
    }
    if (entry.template) {
      return {
        source: 'template',
        role: entry.template,
        originLabel: 'Plantilla «' + (entry.template.name || entry.template.id) + '»',
        originLong: 'Plantilla «' + (entry.template.name || entry.template.id) + '»',
        originClass: 'template'
      };
    }
    return {
      source: 'captain',
      role: null,
      originLabel: 'Capitán',
      originLong: 'Capitán · sesión del capitán',
      originClass: 'captain'
    };
  }
  function roleRouteText(eff) {
    if (eff.source === 'captain' || !eff.role) {
      var cap = captainSummary();
      return {
        main: cap && cap.model ? modelDisplay(cap.provider, cap.model) || cap.model : 'Hereda del capitán',
        sub: cap && (cap.provider || cap.model) ? ((cap.provider || 'sesión') + ' / ' + (cap.model || '—')) : 'Sesión del capitán',
        effort: cap && cap.effort ? effortLabel(cap.effort) : 'Heredar'
      };
    }
    var r = eff.role;
    return {
      main: r.model ? modelDisplay(r.provider, r.model) || r.model : 'Sin modelo',
      sub: (r.provider || 'sin proveedor') + (r.model ? ' / ' + r.model : ''),
      effort: r.reasoningEffort ? effortLabel(r.reasoningEffort) : 'Heredar'
    };
  }
  function unavailableReason(role) {
    if (!role) return '';
    if (!role.provider && !role.model) return '';
    if (!role.provider || !role.model) return 'route_incomplete';
    if (state.catalog.error) return 'catálogo de modelos no disponible';
    if (!state.catalog.loaded) return 'catálogo de modelos cargando';
    if (!findCatalogModel(role.provider, role.model)) return 'model_unavailable: ' + role.provider + '/' + role.model;
    return '';
  }
  function roleIssues(role) {
    var issues = [];
    if (!role) return issues;
    var r = normalizeCandidate(role);
    if (!r.provider && !r.model) {
      // sin ruta: hereda
    } else if (!r.provider || !r.model) {
      issues.push({ code: 'route_incomplete', message: 'route_incomplete: falta proveedor o modelo' });
    } else if (state.catalog.error) {
      issues.push({ code: 'catalog_unavailable', message: 'Catálogo de modelos no disponible: ' + state.catalog.error.message });
    } else if (state.catalog.loaded && !findCatalogModel(r.provider, r.model)) {
      issues.push({ code: 'model_unavailable', message: 'model_unavailable: ' + r.provider + '/' + r.model });
    } else if (r.reasoningEffort) {
      var opts = getEffortOptions(r.provider, r.model);
      if (opts && opts.indexOf(r.reasoningEffort) === -1) {
        issues.push({ code: 'effort_unsupported', message: 'Esfuerzo no compatible con el modelo: ' + r.reasoningEffort });
      }
    }
    if (r.skills.length) {
      if (state.skills.error) {
        issues.push({ code: 'skills_catalog_unavailable', message: 'Catálogo de skills no disponible: ' + state.skills.error.message });
      } else if (state.skills.loaded) {
        var bad = r.skills.filter(function (s) { return !isSkillValid(s); });
        if (bad.length) issues.push({ code: 'skills_missing', message: 'skills_missing: ' + bad.join(', ') });
      }
    }
    if (state.health.error) {
      issues.push({ code: 'policies_unavailable', message: 'Políticas no disponibles: ' + state.health.error.message });
    } else if (r.toolPolicy && state.health.loaded && state.health.policies.indexOf(r.toolPolicy) === -1) {
      issues.push({ code: 'tool_policy_not_allowed', message: 'tool_policy_not_allowed: ' + r.toolPolicy });
    }
    return issues;
  }

  /* ── render principal ───────────────────────────────────────────────── */
  function render() {
    var root = document.getElementById(ROOT_ID);
    if (!root) return;
    if (state.loading && !state.panelLoaded) {
      root.innerHTML = '<div class="atg-loading" role="status">Cargando Agent Teams…</div>';
      return;
    }
    if (!state.panelLoaded && !state.rolesLoaded && state.rolesError) {
      root.innerHTML = renderLoadError();
      applyPendingFocus();
      return;
    }
    var html = '';
    html += renderToolbar();
    html += renderContextLine();
    if (state.banner) html += renderBanner();
    if (state.rolesError && !state.rolesLoaded) {
      html += renderLoadError();
    } else if (state.view === 'editor' && state.editor) {
      html += renderEditor();
    } else if (state.view === 'team-editor' && state.teamEditor) {
      html += renderTeamEditor();
    } else if (state.view === 'templates') {
      html += renderTemplates();
    } else if (state.view === 'applied') {
      html += renderApplied();
    } else if (state.view === 'review') {
      html += renderReview();
    } else {
      html += renderList();
    }
    root.innerHTML = html;
    applyPendingFocus();
  }
  function applyPendingFocus() {
    if (!state.pendingFocus) return;
    var sel = state.pendingFocus;
    state.pendingFocus = null;
    var el = document.querySelector(sel);
    if (el && typeof el.focus === 'function') {
      try { el.focus({ preventScroll: false }); } catch (e) { try { el.focus(); } catch (_e) {} }
    }
  }
  function announce(msg) {
    var live = document.getElementById(LIVE_ID);
    if (!live || !msg) return;
    live.textContent = '';
    setTimeout(function () { if (live) live.textContent = msg; }, 30);
  }
  function renderLoadError() {
    var e = state.rolesError || { code: 'roles_load_failed', message: 'No se pudo cargar /api/v1/roles.' };
    return '<div class="atg-error-card" role="alert">' +
      '<h3>No se pudo cargar el almacén de roles</h3>' +
      '<div><span class="atg-error-code">' + esc(e.code || 'error') + '</span> · ' + esc(e.message || '') + '</div>' +
      '<p class="atg-note">No se muestran valores por defecto ni sustitutos. Revisa el daemon hermes-teamsd y el proxy del sidecar, luego reintenta.</p>' +
      '<div><button type="button" class="atg-btn atg-btn-primary" data-atg="retry-load">Reintentar</button></div>' +
      '</div>';
  }
  function renderToolbar() {
    var html = '<div class="atg-toolbar">';
    if (state.view === 'editor') {
      html += '<button type="button" class="atg-btn" data-atg="cancel-editor">← Volver a roles</button>';
    } else if (state.view === 'team-editor') {
      html += '<button type="button" class="atg-btn" data-atg="cancel-team-editor">← Volver a plantillas</button>';
    } else {
      var a = state.variant === 'A' || state.view === 'list' || state.view === 'review';
      html += '<div class="atg-tabs" role="tablist" aria-label="Vista de configuración de roles">' +
        '<button type="button" class="atg-tab' + (a ? ' is-active' : '') + '" role="tab" id="atg-tab-a" data-atg="tab-a" aria-selected="' + (a ? 'true' : 'false') + '" aria-current="' + (a ? 'page' : 'false') + '" aria-controls="atg-panel-a" tabindex="' + (a ? '0' : '-1') + '">A: Por rol · Recomendada</button>' +
        '<button type="button" class="atg-tab' + (!a ? ' is-active' : '') + '" role="tab" id="atg-tab-b" data-atg="tab-b" aria-selected="' + (!a ? 'true' : 'false') + '" aria-current="' + (!a ? 'page' : 'false') + '" aria-controls="atg-panel-b" tabindex="' + (!a ? '0' : '-1') + '">B: Plantillas de equipo</button>' +
        '</div>';
    }
    html += '<div class="atg-toolbar-actions">' +
      '<button type="button" class="atg-btn" data-atg="refresh"' + (state.refreshing ? ' disabled' : '') + '>' + (state.refreshing ? 'Actualizando…' : 'Actualizar catálogo') + '</button>' +
      '<button type="button" class="atg-btn atg-btn-primary" data-atg="new-role"' + (state.rolesError && !state.rolesLoaded ? ' disabled' : '') + '>Nueva plantilla</button>' +
      '</div></div>';
    return html;
  }
  function renderContextLine() {
    var modelsCount = 0;
    state.catalog.providers.forEach(function (p) { modelsCount += p.models.length; });
    var html = '<div class="atg-context-line" aria-label="Estado de catálogos">';
    html += state.catalog.error
      ? '<span class="atg-context-chip is-err">Modelos: no disponible</span>'
      : '<span class="atg-context-chip' + (state.catalog.loaded ? ' is-ok' : '') + '">Catálogo: ' + modelsCount + ' modelos · ' + state.catalog.providers.length + ' proveedores</span>';
    html += state.skills.error
      ? '<span class="atg-context-chip is-err">Skills: no disponible</span>'
      : '<span class="atg-context-chip' + (state.skills.loaded ? ' is-ok' : '') + '">Skills: ' + state.skills.items.filter(function (s) { return !s.disabled; }).length + ' disponibles</span>';
    html += state.health.error
      ? '<span class="atg-context-chip is-err">Políticas: no disponible</span>'
      : '<span class="atg-context-chip' + (state.health.loaded ? ' is-ok' : '') + '">Políticas: ' + state.health.policies.length + '</span>';
    html += '<span class="atg-context-chip">Borrador local · solo lo persistente va al almacén</span>';
    html += '</div>';
    return html;
  }
  function renderBanner() {
    var b = state.banner;
    if (!b) return '';
    var cls = b.type === 'ok' ? ' is-ok' : (b.type === 'error' ? ' is-error' : (b.type === 'warn' ? ' is-warn' : ' is-info'));
    var actions = '';
    if (b.action === 'reload-roles') actions += '<button type="button" class="atg-btn atg-btn-small" data-atg="reload-roles">Recargar almacén</button>';
    actions += '<button type="button" class="atg-btn atg-btn-small" data-atg="dismiss-banner" aria-label="Cerrar aviso">Cerrar</button>';
    return '<div class="atg-banner' + cls + '" role="' + (b.type === 'error' ? 'alert' : 'status') + '">' +
      '<div class="atg-banner-text">' + esc(b.message || '') + '</div>' +
      '<div class="atg-banner-actions">' + actions + '</div></div>';
  }

  /* ── Vista A: lista por rol ─────────────────────────────────────────── */
  function renderNativeDraftBar() {
    if (!state.native.supported) {
      return '<p class="atg-note" id="atg-native-draft-bar">Borrador nativo no vinculado en este entorno (sin /api/v1/state); el override queda solo en esta pestaña, sin equipo real.</p>';
    }
    var teams = state.native.teams || [];
    if (!teams.length) {
      return '<div class="atg-banner is-warn" id="atg-native-draft-bar" role="status">' +
        '<div class="atg-banner-text">Sin borrador de equipo nativo (staged) para esta sesión/espacio. «Guardar override» exige un borrador real de Agent Teams; crea o deja un plan en borrador, o usa «Guardar plantilla».</div></div>';
    }
    var html = '<div class="atg-card" id="atg-native-draft-bar"><div class="atg-card-title">Borrador de equipo nativo vinculado</div>' +
      '<div class="atg-field-hint">El override puntual se guarda en el borrador real del daemon (POST /api/v1/member/update); no persiste en roles.json ni altera equipos activos.</div>' +
      '<div class="atg-options" role="radiogroup" aria-label="Borrador nativo">';
    teams.forEach(function (t) {
      var active = t.id === state.native.linkedTeamId;
      html += '<button type="button" class="atg-tpl-btn' + (active ? ' is-active' : '') + '" data-atg="select-native-draft" data-team-id="' + esc(t.id) + '" role="radio" aria-checked="' + (active ? 'true' : 'false') + '">' +
        '<strong>' + esc(t.name || t.id) + (active ? ' ✓' : '') + '</strong>' +
        '<small>' + esc(t.id) + ' · ' + esc(t.phase || 'staged') + ' · ' + esc((t.members || []).length) + ' miembros</small></button>';
    });
    html += '</div></div>';
    return html;
  }
  function originHtml(eff, compact) {
    var cls = eff.originClass === 'manual' ? ' atg-origin-manual' : (eff.originClass === 'template' ? ' atg-origin-template' : ' atg-origin-captain');
    var text = compact ? eff.originLabel : eff.originLong;
    var badge = eff.originClass === 'manual' ? ' <span class="atg-origin-badge">override puntual</span>' : '';
    return '<span class="atg-origin' + cls + '">' + esc(text) + badge + '</span>';
  }
  function renderList() {
    var entries = getRoleEntries();
    var html = '<div class="atg-view" id="atg-panel-a" role="tabpanel" aria-labelledby="atg-tab-a">';
    html += '<h2 class="atg-view-title" id="atg-list-title" tabindex="-1">Configuración por rol</h2>';
    html += '<p class="atg-lead">Asigna proveedor y modelo por rol · <strong>Borrador de Ajustes</strong> · los ejemplos no se inventan: los valores salen del almacén del daemon y del catálogo vivo.</p>';
    html += renderNativeDraftBar();
    if (!entries.length) {
      html += '<div class="atg-empty">Aún no hay plantillas de rol en el almacén. Crea la primera con «Nueva plantilla» o edita un rol para guardar un override puntual.</div>';
    } else {
      html += '<div class="atg-table-wrap"><table class="atg-table">' +
        '<caption>Roles de Agent Teams y su ruta efectiva</caption>' +
        '<thead><tr><th scope="col">Rol</th><th scope="col">Proveedor / modelo</th><th scope="col">Esfuerzo</th><th scope="col">Origen</th><th scope="col">Editar</th></tr></thead><tbody>';
      entries.forEach(function (entry) {
        var eff = getEffective(entry);
        var route = roleRouteText(eff);
        var issues = eff.role ? roleIssues(eff.role) : [];
        var unavailable = eff.role ? unavailableReason(eff.role) : '';
        if (eff.role) {
          var ri = issues.filter(function (x) { return x.code === 'model_unavailable' || x.code === 'catalog_unavailable' || x.code === 'route_incomplete'; });
          if (ri.length && !unavailable) unavailable = ri[0].message;
        }
        var otherIssues = issues.filter(function (x) {
          return x.code !== 'model_unavailable' && x.code !== 'catalog_unavailable' && x.code !== 'route_incomplete';
        });
        html += '<tr data-role-key="' + esc(entry.key) + '">' +
          '<td data-label="Rol"><span class="atg-role-name">' + esc(entry.label) + '</span><span class="atg-role-sub">' + esc(entry.id) + ' · ' + esc(entry.baseRole) + '</span></td>' +
          '<td data-label="Proveedor / modelo"><span class="atg-route-main">' + esc(route.main) + '</span><span class="atg-route-sub">' + esc(route.sub) + '</span>' +
          (unavailable ? '<span class="atg-unavailable-inline">' + esc(unavailable) + '</span>' : '') + '</td>' +
          '<td data-label="Esfuerzo">' + esc(route.effort) + '</td>' +
          '<td data-label="Origen">' + originHtml(eff, true) +
          (otherIssues.length ? '<span class="atg-unavailable-inline">' + esc(otherIssues.map(function (x) { return x.message; }).join(' · ')) + '</span>' : '') + '</td>' +
          '<td data-label="Editar"><button type="button" class="atg-btn atg-btn-small' + (eff.source === 'manual' ? ' atg-btn-amber' : '') + '" data-atg="edit-role" data-key="' + esc(entry.key) + '" aria-label="Editar rol ' + esc(entry.label) + '">Editar</button></td>' +
          '</tr>';
      });
      html += '</tbody></table></div>';
      var manualEntries = entries.filter(function (en) { return getEffective(en).source === 'manual'; });
      if (manualEntries.length) {
        var names = manualEntries.map(function (en) { return en.label; }).join(', ');
        html += '<p class="atg-note is-amber">' + esc(names) + (manualEntries.length === 1 ? ' es un override puntual (Manual)' : ' son overrides puntuales (Manual)') + ': origen propio, no herencia del capitán; no cambia la plantilla. Vive solo en este borrador.</p>';
      }
      html += '<div class="atg-list-actions">' +
        '<button type="button" class="atg-btn atg-btn-accent" data-atg="review">Revisar plan</button>' +
        (manualEntries.length ? '<button type="button" class="atg-btn atg-btn-amber" data-atg="edit-exception" data-key="' + esc(manualEntries[0].key) + '">Editar excepción</button>' : '') +
        '<button type="button" class="atg-btn" data-atg="new-role">Nueva plantilla</button>' +
        '</div>';
      html += '<p class="atg-note">Selector de variante: A tabla por rol · B plantillas con vista previa de diferencias y excepciones. Guardar plantilla no altera equipos activos.</p>';
    }
    html += '</div>';
    return html;
  }

  /* ── Vista B: plantillas de equipo ──────────────────────────────────── */
  function findSavedTeamTemplate(id) {
    return (state.teamTemplates || []).filter(function (t) { return t && t.id === id; })[0] || null;
  }
  function selectedTeamTemplate() {
    var saved = findSavedTeamTemplate(state.selectedTemplateId);
    if (saved) return saved;
    var builtin = TEAM_TEMPLATES.filter(function (t) { return t.id === state.selectedTemplateId; })[0];
    if (builtin) return builtin;
    return (state.teamTemplates && state.teamTemplates[0]) || TEAM_TEMPLATES[0];
  }
  function slugifyTeamId(text) {
    return String(text || '').toLowerCase()
      .normalize('NFD').replace(/[\u0300-\u036f]/g, '')
      .replace(/[^a-z0-9._-]+/g, '-')
      .replace(/^[^a-z0-9]+|[^a-z0-9]+$/g, '')
      .slice(0, 64);
  }
  function roleByIdMap() {
    var map = {};
    (state.roles || []).forEach(function (r) { if (r && r.id) map[r.id] = r; });
    return map;
  }
  function slotKeyForBaseRole(baseRole) {
    var b = String(baseRole || '').toLowerCase();
    for (var i = 0; i < ROLE_SLOTS.length; i++) {
      if (ROLE_SLOTS[i].baseRole === b) return ROLE_SLOTS[i].key;
    }
    return null;
  }
  function pickModelFor(providerIndex) {
    var providers = state.catalog.providers || [];
    if (!providers.length) return null;
    var p = providers[Math.min(providerIndex, providers.length - 1)];
    if (!p || !p.models.length) return null;
    return p.models[0];
  }
  function pickPresetEffort(provider, model, preferred) {
    var opts = getEffortOptions(provider, model);
    if (!opts || !opts.length) return '';
    if (preferred && opts.indexOf(preferred) !== -1) return preferred;
    if (opts.indexOf('low') !== -1) return 'low';
    return opts[0];
  }
  function presetSkills(names) {
    return (names || []).filter(function (n) { return isSkillValid(n); });
  }
  function savedOrPicked(entry, model) {
    var saved = entry.template;
    if (saved && saved.provider && saved.model && state.catalog.loaded && findCatalogModel(saved.provider, saved.model)) {
      return { provider: saved.provider, model: normalizeModelValue(saved.model) };
    }
    if (model && state.catalog.loaded) return { provider: model.provider, model: model.id };
    return null;
  }
  function buildTeamDesired(templateId) {
    var entries = getRoleEntries();
    var team = TEAM_TEMPLATES.filter(function (t) { return t.id === templateId; })[0] || TEAM_TEMPLATES[0];
    var m0 = pickModelFor(0);
    var m1 = pickModelFor(1);
    var out = {};
    entries.forEach(function (entry) {
      if (!entry.slot || !state.catalog.loaded || state.catalog.error) {
        out[entry.key] = { unchanged: true };
        return;
      }
      var key = entry.slot.key;
      var def = null;
      if (templateId === 'estandar') {
        if (key === 'revisor') {
          var r = savedOrPicked(entry, m0);
          if (r) def = {
            provider: r.provider, model: r.model,
            effort: pickPresetEffort(r.provider, r.model, 'low'),
            prompt: 'Revisa en solo lectura; carga las skills y no edites archivos.',
            skills: presetSkills(['impeccable', 'bocetos']),
            policy: 'strict-readonly'
          };
        }
      } else if (templateId === 'revision-codigo') {
        if (key === 'revisor') {
          var r2 = savedOrPicked(entry, m0);
          if (r2) def = {
            provider: r2.provider, model: r2.model,
            effort: pickPresetEffort(r2.provider, r2.model, 'medium'),
            prompt: 'Revisa el código y los entregables en solo lectura; señala riesgos y faltantes sin editar archivos.',
            skills: presetSkills(['impeccable', 'agent-teams']),
            policy: 'strict-readonly'
          };
        } else if (key === 'ejecutor') {
          var e1 = savedOrPicked(entry, m1);
          if (e1) def = {
            provider: e1.provider, model: e1.model,
            effort: pickPresetEffort(e1.provider, e1.model, 'medium'),
            prompt: 'Implementa los cambios del alcance asignado y verifica con comandos reales.',
            skills: presetSkills(['agent-teams']),
            policy: 'coding'
          };
        }
      } else if (templateId === 'investigacion') {
        if (key === 'revisor') {
          var r3 = savedOrPicked(entry, m0);
          if (r3) def = {
            provider: r3.provider, model: r3.model,
            effort: pickPresetEffort(r3.provider, r3.model, 'low'),
            prompt: 'Verifica fuentes y citas; revisa en solo lectura.',
            skills: presetSkills(['grounded-citations']),
            policy: 'strict-readonly'
          };
        } else if (key === 'planificador') {
          var p3 = savedOrPicked(entry, m1 || m0);
          if (p3) def = {
            provider: p3.provider, model: p3.model,
            effort: pickPresetEffort(p3.provider, p3.model, 'medium'),
            prompt: 'Descompone la pregunta de investigación en tareas verificables.',
            skills: presetSkills(['grounded-citations']),
            policy: 'coding'
          };
        }
      }
      if (!def) {
        out[entry.key] = { unchanged: true };
        return;
      }
      var role = normalizeCandidate({
        id: entry.id,
        name: entry.label + ' · ' + team.name,
        baseRole: entry.baseRole,
        provider: def.provider,
        model: def.model,
        reasoningEffort: def.effort,
        executionPrompt: def.prompt,
        skills: def.skills,
        toolPolicy: def.policy,
        enabled: true
      });
      if (entry.template && entry.template.revision != null) role.revision = entry.template.revision;
      out[entry.key] = { mode: 'custom', role: role, teamName: team.name };
    });
    return out;
  }
  function previewInfo(entry, desired, team) {
    var eff = getEffective(entry);
    if (eff.source === 'manual') {
      return { state: 'manual', route: roleRouteText(eff), origin: eff.originLong };
    }
    var d = desired[entry.key];
    if (!d || d.unchanged || !d.role) {
      return { state: 'same', route: roleRouteText(eff), origin: eff.originLong };
    }
    var currentRole = eff.role;
    var changed = eff.source === 'captain' || !currentRole || !sameRoleConfig(currentRole, d.role);
    if (!changed) {
      return { state: 'same', route: roleRouteText(eff), origin: eff.originLong };
    }
    return {
      state: 'change',
      route: roleRouteText({ source: 'team', role: d.role }),
      origin: 'Origen: Plantilla «' + team.name + '»'
    };
  }
  function renderTemplates() {
    var team = selectedTeamTemplate();
    var isSaved = !!findSavedTeamTemplate(team.id);
    var entries = getRoleEntries();
    var rMap = roleByIdMap();
    var html = '<div class="atg-view" id="atg-panel-b" role="tabpanel" aria-labelledby="atg-tab-b">';
    html += '<h2 class="atg-view-title" id="atg-templates-title" tabindex="-1">Plantillas de equipo</h2>';
    html += '<p class="atg-lead">Elige un conjunto nombrado → revisa diferencias por rol → aplica al borrador. Aplicar no guarda ni altera equipos activos.</p>';
    html += '<div class="atg-b-layout"><div class="atg-tpl-list" role="group" aria-label="Plantillas de equipo">';
    html += '<div class="atg-tpl-section-head"><h3>Plantillas guardadas</h3>' +
      '<button type="button" class="atg-btn atg-btn-small atg-btn-primary" data-atg="new-team-template">' +
      '+ Nueva plantilla de equipo</button></div>';
    if (state.teamTemplatesError) {
      html += '<p class="atg-note" style="color:var(--warning)">No se pudieron cargar las plantillas guardadas (' + esc(state.teamTemplatesError.code || 'error') + ').</p>';
    } else if (!state.teamTemplates.length) {
      html += '<p class="atg-note">Aún no hay plantillas de equipo guardadas. Crea una para agrupar tus roles.</p>';
    } else {
      state.teamTemplates.forEach(function (t) {
        var active = t.id === team.id;
        var count = Array.isArray(t.roleTemplateIds) ? t.roleTemplateIds.length : 0;
        html += '<button type="button" class="atg-tpl-btn' + (active ? ' is-active' : '') + '" data-atg="select-template" data-id="' + esc(t.id) + '" aria-pressed="' + (active ? 'true' : 'false') + '">' +
          '<span>' + esc(t.name) + (active ? ' ✓' : '') + ' <em class="atg-tpl-count">(' + count + ' roles)</em></span>' +
          '<small>' + esc(t.description || t.id) + '</small></button>';
      });
    }
    html += '<h3 style="margin-top:14px">Plantillas integradas</h3>';
    TEAM_TEMPLATES.forEach(function (t) {
      var active = !isSaved && t.id === team.id;
      html += '<button type="button" class="atg-tpl-btn' + (active ? ' is-active' : '') + '" data-atg="select-template" data-id="' + esc(t.id) + '" aria-pressed="' + (active ? 'true' : 'false') + '">' +
        '<span>' + esc(t.name) + (active ? ' ✓' : '') + '</span><small>' + esc(t.desc) + '</small></button>';
    });
    html += '<p class="atg-note">Ejemplo de catálogo vivo: ' + (state.catalog.loaded && !state.catalog.error ? 'modelos y skills actuales' : 'catálogo no disponible') + '.</p></div>';

    html += '<div class="atg-preview" role="region" aria-label="Vista previa de plantilla">';
    if (isSaved) {
      var roleIds = Array.isArray(team.roleTemplateIds) ? team.roleTemplateIds : [];
      var missingIds = [];
      var baseCounts = {};
      var hasManual = false;
      var anyChange = false;
      var rows = '';
      roleIds.forEach(function (rid) {
        var r = rMap[rid];
        if (!r) {
          missingIds.push(rid);
          rows += '<div class="atg-preview-row is-missing">' +
            '<div><strong>' + esc(rid) + '</strong> <span class="atg-badge-missing">Rol faltante en /api/v1/roles</span></div>' +
            '<div class="atg-note">Edita la plantilla para quitar o reemplazar este ID antes de aplicarla.</div></div>';
          return;
        }
        var br = String(r.baseRole || 'engineer').toLowerCase();
        baseCounts[br] = (baseCounts[br] || 0) + 1;
        var slotKey = slotKeyForBaseRole(br);
        var draftKey = slotKey || r.id;
        var isManual = !!state.overrides[draftKey];
        if (isManual) hasManual = true;
        var entry = entries.filter(function (e) { return e.key === draftKey; })[0];
        var eff = entry ? getEffective(entry) : null;
        var different = !isManual && (!eff || eff.source === 'captain' || !eff.role || !sameRoleConfig(eff.role, r));
        if (different) anyChange = true;
        var cls = isManual ? ' is-manual' : (different ? ' is-change' : '');
        var routeStr = (r.provider || 'hereda') + (r.model ? ' / ' + r.model : '');
        var skillsCount = Array.isArray(r.skills) ? r.skills.length : 0;
        rows += '<div class="atg-preview-row' + cls + '">' +
          '<div><strong>' + esc(r.name || r.id) + '</strong> <span class="atg-team-role-meta">(' + esc(r.id) + ' · ' + esc(br) + ' · ' + esc(r.toolPolicy || 'coding') + ')</span>' +
          (slotKey ? '' : ' <span class="atg-badge-custom">rol adicional</span>') + '</div>' +
          '<div class="atg-note">' + esc(routeStr) + ' · esfuerzo: ' + esc(effortLabel(r.reasoningEffort || 'inherit')) + (skillsCount ? ' · ' + skillsCount + ' skills' : '') + '</div>';
        if (isManual) {
          rows += '<div class="atg-change-tag" style="color:var(--warning);border-color:var(--warning)">⚠ Excepción manual · se conserva</div>';
        } else if (different) {
          rows += '<div class="atg-change-tag is-change">se aplicará</div>';
        } else {
          rows += '<div class="atg-change-tag is-same">sin cambio</div>';
        }
        rows += '</div>';
      });
      var dupBases = Object.keys(baseCounts).filter(function (k) { return baseCounts[k] > 1; });
      html += '<div class="atg-tpl-section-head"><h3>Vista previa: ' + esc(team.name) + ' <span class="atg-team-role-meta">(' + esc(team.id) + ')</span></h3></div>';
      if (team.description) html += '<p class="atg-note">' + esc(team.description) + '</p>';
      if (missingIds.length) {
        html += '<div class="atg-banner is-error" role="alert"><div class="atg-banner-text">Faltan ' + missingIds.length + ' rol(es) en el almacén (' + esc(missingIds.join(', ')) + '). Fail-closed: corrige la plantilla antes de aplicarla.</div></div>';
      }
      if (dupBases.length) {
        html += '<div class="atg-banner is-warn"><div class="atg-banner-text">Aviso: hay roles base repetidos (' + esc(dupBases.join(', ')) + ').</div></div>';
      }
      if (hasManual) {
        html += '<div class="atg-banner is-warn"><div class="atg-banner-text">⚠ Excepción manual (override puntual): se conserva; no se pisa ni se guarda en la plantilla.</div></div>';
      }
      if (state.confirmDeleteTeamId === team.id) {
        html += '<div class="atg-banner is-error" role="alert"><div class="atg-banner-text">¿Eliminar la plantilla de equipo «' + esc(team.name) + '»? Los roles individuales no se borran.</div>' +
          '<div class="atg-banner-actions"><button type="button" class="atg-btn atg-btn-small atg-btn-danger" data-atg="confirm-delete-team" data-id="' + esc(team.id) + '">Sí, eliminar</button>' +
          '<button type="button" class="atg-btn atg-btn-small" data-atg="cancel-delete-team">No</button></div></div>';
      }
      html += '<div class="atg-preview-rows">' + rows + '</div>';
      html += '<div class="atg-preview-actions">' +
        '<button type="button" class="atg-btn atg-btn-primary" data-atg="apply-template"' + ((missingIds.length || !roleIds.length || state.catalog.error || !state.catalog.loaded) ? ' disabled' : '') + '>Aplicar al borrador</button>' +
        '<button type="button" class="atg-btn atg-btn-accent" data-atg="edit-team-template" data-id="' + esc(team.id) + '">Editar plantilla</button>' +
        '<button type="button" class="atg-btn atg-btn-danger" data-atg="delete-team-template" data-id="' + esc(team.id) + '">Eliminar plantilla</button>' +
        '<button type="button" class="atg-btn" data-atg="back-list">Volver sin cambios</button>' +
        '</div></div></div>';
      html += '</div>';
      return html;
    }

    var desired = buildTeamDesired(team.id);
    html += '<h3>Vista previa: ' + esc(team.name) + '</h3>';
    var hasManualB = false;
    var anyChangeB = false;
    var firstKey = null;
    var rowsB = '';
    entries.forEach(function (entry) {
      var info = describePreviewRow(entry, team, desired);
      if (info.state === 'manual') hasManualB = true;
      if (info.state === 'change') { anyChangeB = true; if (!firstKey) firstKey = entry.key; }
      if (info.state === 'manual' && !firstKey) firstKey = entry.key;
      var cls = info.state === 'change' ? ' is-change' : (info.state === 'manual' ? ' is-manual' : '');
      rowsB += '<div class="atg-preview-row' + cls + '" data-preview-key="' + esc(entry.key) + '">' +
        '<div><strong>' + esc(entry.label) + '</strong> · ' + esc(info.route.main) + ' · ' + esc(info.route.effort) + '</div>';
      if (info.state === 'manual') {
        rowsB += '<div class="atg-change-tag" style="color:var(--warning);border-color:var(--warning)">⚠ Excepción manual (override puntual) · se conserva</div>' +
          '<div class="atg-origin is-amber">' + esc(info.origin) + ': se conserva; no se pisa ni se guarda en la plantilla.</div>';
      } else if (info.state === 'change') {
        rowsB += '<div class="atg-change-tag is-change">cambia</div><div class="atg-note">' + esc(info.origin) + '</div>';
      } else {
        rowsB += '<div class="atg-change-tag is-same">sin cambio</div><div class="atg-note">' + esc(info.origin) + '</div>';
      }
      rowsB += '</div>';
    });
    if (hasManualB) {
      html += '<div class="atg-banner is-warn"><div class="atg-banner-text">⚠ Excepción manual (override puntual): se conserva; no se pisa ni se guarda en la plantilla.</div></div>';
    }
    html += '<div class="atg-preview-rows">' + rowsB + '</div>';
    html += '<p class="atg-note">Lo que cambia se marca en azul; el override puntual (Manual) se muestra y no se sobrescribe. ' + (anyChangeB ? '' : 'El borrador ya coincide con esta plantilla.') + '</p>';
    html += '<div class="atg-preview-actions">' +
      '<button type="button" class="atg-btn atg-btn-primary" data-atg="apply-template"' + ((state.catalog.error || !state.catalog.loaded || !anyChangeB) ? ' disabled' : '') + '>Aplicar al borrador</button>' +
      '<button type="button" class="atg-btn atg-btn-accent" data-atg="edit-template-role" data-key="' + esc(firstKey || (entries[0] ? entries[0].key : '')) + '">Editar con el editor de rol</button>' +
      '<button type="button" class="atg-btn" data-atg="back-list">Volver sin cambios</button>' +
      '</div></div></div>';
    html += '<p class="atg-note">Aplicar escribe solo en el borrador; no guarda ni altera equipos activos. El override puntual (Manual) prevalece sobre la plantilla hasta restablecerlo.</p>';
    html += '</div>';
    return html;
  }
  function openTeamEditor(teamId) {
    var existing = teamId ? findSavedTeamTemplate(teamId) : null;
    state.confirmDeleteTeamId = null;
    state.teamEditor = {
      isNew: !existing,
      id: existing ? existing.id : '',
      idDirty: !!existing,
      name: existing ? (existing.name || '') : '',
      description: existing ? (existing.description || '') : '',
      roleTemplateIds: existing && Array.isArray(existing.roleTemplateIds) ? existing.roleTemplateIds.slice() : [],
      revision: existing && existing.revision != null ? existing.revision : null,
      errors: [],
      saveError: null
    };
    state.view = 'team-editor';
    state.variant = 'B';
    state.banner = null;
    state.pendingFocus = '#atg-team-name';
    render();
    announce(existing ? 'Editando plantilla de equipo «' + existing.name + '».' : 'Nueva plantilla de equipo.');
  }
  function renderTeamEditor() {
    var te = state.teamEditor;
    var selectedSet = {};
    te.roleTemplateIds.forEach(function (id) { selectedSet[id] = true; });
    var baseCounts = {};
    (state.roles || []).forEach(function (r) {
      if (selectedSet[r.id]) {
        var b = String(r.baseRole || 'engineer').toLowerCase();
        baseCounts[b] = (baseCounts[b] || 0) + 1;
      }
    });
    var dupBases = Object.keys(baseCounts).filter(function (k) { return baseCounts[k] > 1; });
    var html = '<div class="atg-view" id="atg-team-editor-view">';
    html += '<h2 class="atg-view-title" tabindex="-1">' + (te.isNew ? 'Nueva plantilla de equipo' : 'Editar plantilla de equipo: ' + esc(te.name || te.id)) + '</h2>';
    if (te.saveError) {
      html += '<div class="atg-banner is-error" role="alert"><div class="atg-banner-text">' + esc(te.saveError) + '</div></div>';
    }
    if (te.errors && te.errors.length) {
      html += '<div class="atg-banner is-error" role="alert"><div class="atg-banner-text">' +
        te.errors.map(function (e) { return esc((e.field ? e.field + ': ' : '') + (e.message || e.code)); }).join(' · ') +
        '</div></div>';
    }
    html += '<div class="atg-form-grid">';
    html += '<div class="atg-field"><label for="atg-team-name">Nombre</label>' +
      '<input id="atg-team-name" class="atg-input" type="text" data-atg="team-name" maxlength="80" placeholder="Ej. General Nube" value="' + esc(te.name) + '"></div>';
    html += '<div class="atg-field"><label for="atg-team-id">ID estable</label>' +
      '<input id="atg-team-id" class="atg-input" type="text" data-atg="team-id" maxlength="64" placeholder="general-nube" value="' + esc(te.id) + '"' + (te.isNew ? '' : ' readonly') + '>' +
      '<small class="atg-note">Solo minúsculas, números, ".", "_" o "-" (2..64 caracteres).</small></div>';
    html += '<div class="atg-field" style="grid-column:1/-1"><label for="atg-team-desc">Descripción</label>' +
      '<input id="atg-team-desc" class="atg-input" type="text" data-atg="team-desc" maxlength="400" placeholder="Descripción breve del equipo" value="' + esc(te.description) + '"></div>';
    html += '</div>';
    html += '<div class="atg-field" style="margin-top:12px"><label>Roles incluidos (' + te.roleTemplateIds.length + ' seleccionados)</label>';
    if (!te.roleTemplateIds.length) {
      html += '<p class="atg-note" style="color:var(--warning)">Selecciona al menos 1 rol guardado.</p>';
    }
    if (dupBases.length) {
      html += '<div class="atg-banner is-warn"><div class="atg-banner-text">Aviso: hay roles base duplicados (' + esc(dupBases.join(', ')) + ').</div></div>';
    }
    html += '<div class="atg-team-checklist">';
    if (!state.roles || !state.roles.length) {
      html += '<p class="atg-note">No hay roles guardados en /api/v1/roles. Crea primero tus roles.</p>';
    } else {
      state.roles.forEach(function (r) {
        var checked = !!selectedSet[r.id];
        var routeStr = (r.provider || 'hereda') + (r.model ? ' / ' + r.model : '');
        html += '<label class="atg-team-check-item' + (checked ? ' is-checked' : '') + '">' +
          '<input type="checkbox" data-atg="toggle-team-role" data-role-id="' + esc(r.id) + '"' + (checked ? ' checked' : '') + '>' +
          '<span><strong>' + esc(r.name || r.id) + '</strong> <em class="atg-team-role-meta">(' + esc(r.id) + ' · ' + esc(r.baseRole || 'engineer') + ' · ' + esc(r.toolPolicy || 'coding') + ')</em><br><small>' + esc(routeStr) + '</small></span></label>';
      });
    }
    html += '</div></div>';
    html += '<div class="atg-preview-actions" style="margin-top:14px">' +
      '<button type="button" class="atg-btn atg-btn-primary" data-atg="save-team-template"' + (state.saving ? ' disabled' : '') + '>' + (state.saving ? 'Guardando…' : 'Guardar plantilla de equipo') + '</button>' +
      '<button type="button" class="atg-btn" data-atg="cancel-team-editor">Cancelar</button>' +
      '</div></div>';
    return html;
  }
  function saveTeamEditor() {
    var te = state.teamEditor;
    if (!te || state.saving) return;
    var payload = {
      id: String(te.id || '').trim(),
      name: String(te.name || '').trim(),
      description: String(te.description || '').trim(),
      roleTemplateIds: te.roleTemplateIds.slice()
    };
    if (te.revision != null) payload.revision = te.revision;
    state.saving = true;
    te.errors = [];
    te.saveError = null;
    render();
    request(apiBase() + '/api/v1/team-templates/validate', { method: 'POST', body: payload }).then(function (v) {
      if (!v || v.ok === false) {
        state.saving = false;
        te.errors = (v && Array.isArray(v.errors)) ? v.errors : [{ message: 'Validación fallida.' }];
        render();
        return;
      }
      return request(apiBase() + '/api/v1/team-templates/' + encodeURIComponent(payload.id), {
        method: 'PUT',
        body: payload
      }).then(function () {
        return loadTeamTemplates().then(function () {
          state.saving = false;
          state.selectedTemplateId = payload.id;
          state.teamSelectedManually = true;
          state.teamEditor = null;
          state.view = 'templates';
          state.variant = 'B';
          state.banner = { type: 'info', message: 'Plantilla de equipo «' + payload.name + '» guardada.' };
          state.pendingFocus = '#atg-templates-title';
          render();
          announce(state.banner.message);
        });
      });
    }).catch(function (e) {
      state.saving = false;
      te.saveError = (e && e.message) ? e.message : String(e);
      render();
    });
  }
  function deleteSavedTeamTemplate(id) {
    if (!id || state.saving) return;
    state.saving = true;
    render();
    request(apiBase() + '/api/v1/team-templates/' + encodeURIComponent(id), { method: 'DELETE' }).then(function () {
      return loadTeamTemplates().then(function () {
        state.saving = false;
        state.confirmDeleteTeamId = null;
        if (state.selectedTemplateId === id) {
          state.selectedTemplateId = (state.teamTemplates[0] && state.teamTemplates[0].id) || TEAM_TEMPLATES[0].id;
        }
        state.banner = { type: 'info', message: 'Plantilla de equipo eliminada.' };
        render();
        announce(state.banner.message);
      });
    }).catch(function (e) {
      state.saving = false;
      state.confirmDeleteTeamId = null;
      state.banner = { type: 'error', message: 'Error al eliminar plantilla: ' + ((e && e.message) || String(e)) };
      render();
    });
  }
  function applySelectedTemplate() {
    var team = selectedTeamTemplate();
    var isSaved = !!findSavedTeamTemplate(team.id);
    var entries = getRoleEntries();
    if (state.catalog.error || !state.catalog.loaded) {
      state.banner = { type: 'error', message: 'No se puede aplicar la plantilla sin catálogo de modelos vigente.' };
      render();
      return;
    }
    state.appliedSnapshot = {
      overrides: Object.assign({}, state.overrides),
      inheritFlags: Object.assign({}, state.inheritFlags),
      pendingTemplates: Object.assign({}, state.pendingTemplates)
    };
    var changed = 0;
    if (isSaved) {
      var rMap = roleByIdMap();
      var roleIds = Array.isArray(team.roleTemplateIds) ? team.roleTemplateIds : [];
      var missing = roleIds.filter(function (rid) { return !rMap[rid]; });
      if (missing.length) {
        state.banner = { type: 'error', message: 'Fail-closed: faltan roles en el almacén (' + missing.join(', ') + ').' };
        render();
        return;
      }
      roleIds.forEach(function (rid) {
        var r = rMap[rid];
        var key = slotKeyForBaseRole(r.baseRole) || r.id;
        if (state.overrides[key]) return;
        state.pendingTemplates[key] = { teamName: team.name, role: r };
        delete state.inheritFlags[key];
        changed++;
      });
    } else {
      var desired = buildTeamDesired(team.id);
      entries.forEach(function (entry) {
        if (state.overrides[entry.key]) return;
        var d = desired[entry.key];
        if (!d || d.unchanged || !d.role) return;
        var eff = getEffective(entry);
        var currentRole = eff.role;
        var different = eff.source === 'captain' || !currentRole || !sameRoleConfig(currentRole, d.role);
        if (!different) return;
        state.pendingTemplates[entry.key] = { teamName: team.name, role: d.role };
        delete state.inheritFlags[entry.key];
        changed++;
      });
    }
    state.appliedTeamId = team.id;
    state.appliedError = null;
    state.view = 'applied';
    state.banner = null;
    state.pendingFocus = '#atg-applied-title';
    render();
    announce('Plantilla «' + team.name + '» aplicada al borrador' + (changed ? ' (' + changed + ' roles cambiados)' : ' (sin cambios)') + '; aún sin guardar.');
  }
  function renderApplied() {
    var entries = getRoleEntries();
    var team = findSavedTeamTemplate(state.appliedTeamId) || TEAM_TEMPLATES.filter(function (t) { return t.id === state.appliedTeamId; })[0];
    var teamName = team ? team.name : 'plantilla';
    var html = '<div class="atg-view" id="atg-applied-view">';
    html += '<h2 class="atg-view-title" id="atg-applied-title" tabindex="-1">Borrador actualizado (sin guardar)</h2>';
    html += '<div class="atg-banner is-info"><div class="atg-banner-text">Aplicado al borrador desde la plantilla «' + esc(teamName) + '». Aún sin guardar; los equipos activos no cambian.</div></div>';
    if (state.appliedError) {
      html += '<div class="atg-banner is-error" role="alert"><div class="atg-banner-text">' + esc(state.appliedError) + '</div>' +
        '<div class="atg-banner-actions"><button type="button" class="atg-btn atg-btn-small" data-atg="reload-roles">Recargar almacén</button></div></div>';
    }
    html += '<div class="atg-applied-list">';
    entries.forEach(function (entry) {
      var eff = getEffective(entry);
      var route = roleRouteText(eff);
      var manual = eff.source === 'manual';
      var originText = manual ? 'Manual (override puntual conservado)' : (eff.originLong || eff.originLabel);
      html += '<div class="atg-applied-row' + (manual ? ' is-manual' : '') + '" data-applied-key="' + esc(entry.key) + '">' +
        '<div><strong>' + esc(entry.label) + ' · ' + esc(route.main) + ' · ' + esc(route.effort) + '</strong></div>' +
        '<div class="' + (manual ? 'atg-origin-manual' : '') + '">Origen: ' + esc(originText) + '</div></div>';
    });
    html += '</div>';
    html += '<p class="atg-note">Si descartas no se guarda nada. <strong>Guardar para próximos equipos</strong> (persistente, plantillas del daemon) no altera activos; el override puntual solo vive en este borrador.</p>';
    html += '<div class="atg-list-actions">' +
      '<button type="button" class="atg-btn" data-atg="cancel-applied">Cancelar</button>' +
      '<button type="button" class="atg-btn atg-btn-primary" data-atg="save-applied"' + (state.saving ? ' disabled' : '') + '>' + (state.saving ? 'Guardando…' : 'Guardar para próximos equipos') + '</button>' +
      '<button type="button" class="atg-btn atg-btn-accent" data-atg="applied-to-editor">Volver al editor</button>' +
      '</div>';
    html += '<p class="atg-note">Ejemplo rotulado · datos del catálogo vivo; guardar plantilla no altera equipos activos.</p>';
    html += '</div>';
    return html;
  }
  function saveAppliedTeam() {
    if (state.saving) return;
    var entries = getRoleEntries();
    var pendingKeys = Object.keys(state.pendingTemplates).filter(function (key) {
      return state.pendingTemplates[key] && state.pendingTemplates[key].role && !state.overrides[key];
    });
    if (!pendingKeys.length) {
      state.banner = { type: 'info', message: 'No hay cambios de plantilla que guardar: el borrador ya coincide con las plantillas del almacén.' };
      state.view = 'list';
      state.pendingFocus = '#atg-list-title';
      render();
      return;
    }
    state.saving = true;
    state.appliedError = null;
    render();
    var saved = [];
    var chain = Promise.resolve();
    pendingKeys.forEach(function (key) {
      chain = chain.then(function () {
        var entry = null;
        entries.forEach(function (e) { if (e.key === key) entry = e; });
        if (!entry) return null;
        var role = normalizeCandidate(Object.assign({}, state.pendingTemplates[key].role, { id: entry.id }));
        var cand = Object.assign({}, role);
        if (entry.template && entry.template.revision != null) cand.revision = entry.template.revision;
        return request(apiBase() + '/api/v1/roles/validate', { method: 'POST', body: cand }).then(function (val) {
          if (val && val.ok === false) {
            var msgs = (val.errors || []).map(function (x) { return (x.code ? x.code + ': ' : '') + (x.message || 'Inválido'); });
            var err = new Error(msgs.join('; ') || 'Validación rechazada');
            err.code = (val.errors && val.errors[0] && val.errors[0].code) || 'validation_failed';
            throw err;
          }
          var body = (val && val.role) ? Object.assign({}, val.role) : cand;
          body.id = entry.id;
          if (entry.template && entry.template.revision != null) body.revision = entry.template.revision;
          return request(apiBase() + '/api/v1/roles/' + encodeURIComponent(entry.id), { method: 'PUT', body: body });
        }).then(function (resp) {
          var savedRole = (resp && resp.role) ? resp.role : Object.assign({}, role, { revision: resp && resp.revision });
          if (!savedRole.id) savedRole.id = entry.id;
          upsertRole(savedRole);
          delete state.pendingTemplates[key];
          saved.push(savedRole.name || entry.label);
        });
      });
    });
    chain.then(function () {
      state.saving = false;
      state.appliedSnapshot = null;
      state.view = 'list';
      state.banner = {
        type: 'ok',
        message: 'Guardadas ' + saved.length + ' plantilla' + (saved.length === 1 ? '' : 's') + ' para próximos equipos (' + saved.join(', ') + '). El override puntual se conservó en el borrador; los equipos activos no se alteran.'
      };
      state.pendingFocus = '#atg-list-title';
      render();
      announce(state.banner.message);
    }).catch(function (e) {
      state.saving = false;
      state.appliedError = describeApiError(e);
      render();
      announce('Error al guardar plantillas: ' + state.appliedError);
    });
  }
  function upsertRole(role) {
    if (!role || !role.id) return;
    var replaced = false;
    state.roles = state.roles.map(function (r) {
      if (r && r.id === role.id) { replaced = true; return role; }
      return r;
    });
    if (!replaced) state.roles.push(role);
  }

  /* ── Revisión de plan ───────────────────────────────────────────────── */
  function renderReview() {
    var entries = getRoleEntries();
    var manualEntries = entries.filter(function (e) { return getEffective(e).source === 'manual'; });
    var html = '<div class="atg-view" id="atg-review-view">';
    html += '<h2 class="atg-view-title" id="atg-review-title" tabindex="-1">Revisión de plan · borrador de Ajustes</h2>';
    html += '<p class="atg-lead">Cómo se verá el equipo antes de lanzarlo · <strong>Borrador «Ajustes Agent Teams»</strong> (ejemplo rotulado; no guarda ni altera equipos activos).</p>';
    html += '<div class="atg-review-list">';
    entries.forEach(function (entry) {
      var eff = getEffective(entry);
      var route = roleRouteText(eff);
      var manual = eff.source === 'manual';
      var origin = manual ? 'Origen: Manual · override puntual de este equipo' : 'Origen: ' + eff.originLong;
      html += '<div class="atg-review-card' + (manual ? ' is-manual' : '') + '" data-review-key="' + esc(entry.key) + '">' +
        '<div class="atg-review-head"><span class="atg-review-role">' + esc(entry.label) + '</span>' +
        (manual ? '<span class="atg-origin-manual">⚠ Excepción de miembro · Manual</span>' : '') + '</div>' +
        '<div class="atg-review-route">' + esc(route.main) + ' · ' + esc(route.effort) + '</div>' +
        '<div class="atg-review-origin' + (manual ? ' is-manual' : (eff.originClass === 'template' ? ' is-template' : '')) + '">' + esc(origin) + '</div>';
      if (manual) {
        html += '<div class="atg-note">Override puntual de este equipo: no hereda del capitán ni modifica la plantilla.</div>';
      }
      html += '</div>';
    });
    html += '</div>';
    html += '<p class="atg-note is-amber">La excepción de miembro se marca con color y la palabra «Excepción»; nunca se presenta como herencia ni como plantilla.</p>';
    html += '<div class="atg-list-actions">' +
      '<button type="button" class="atg-btn" data-atg="back-list">Volver al borrador</button>' +
      (manualEntries.length ? '<button type="button" class="atg-btn atg-btn-amber" data-atg="edit-exception" data-key="' + esc(manualEntries[0].key) + '">Editar excepción</button>' : '') +
      '</div>';
    html += '<p class="atg-note">Ejemplo rotulado: datos del borrador y catálogo vigentes; no guarda ni altera equipos activos.</p>';
    html += '</div>';
    return html;
  }

  /* ── Editor de rol ──────────────────────────────────────────────────── */
  function effectiveOriginForEditor(ed) {
    if (ed.mode === 'inherit') {
      return { text: 'Capitán · sesión del capitán', cls: 'captain' };
    }
    if (ed.scope === 'override') {
      return { text: 'Manual · override puntual (no persiste)', cls: 'manual' };
    }
    if (!ed.isNew && ed.originSource === 'template' && ed.name) {
      return { text: 'Plantilla «' + ed.name + '»', cls: 'template' };
    }
    return { text: 'Persistente · plantilla (se guardará como «' + (ed.name || '…') + '»)', cls: 'template' };
  }
  function openEditor(key, opts) {
    opts = opts || {};
    var entries = getRoleEntries();
    if (opts.isNew) {
      var newEd = {
        key: 'new:' + String(Date.now()),
        isNew: true,
        id: '',
        name: '',
        baseRole: 'engineer',
        mode: 'custom',
        scope: 'template',
        provider: '',
        model: '',
        reasoningEffort: '',
        executionPrompt: '',
        skills: [],
        toolPolicy: 'coding',
        revision: null,
        originSource: 'new',
        currentOrigin: 'Nueva · aún sin guardar',
        enabled: true,
        search: '',
        skillsQuery: '',
        errors: [],
        saveError: null,
        conflict: false,
        deleteConfirm: false,
        saving: false,
        savingAction: null,
        slotLabel: 'Nueva plantilla'
      };
      state.editor = newEd;
      state.view = 'editor';
      state.banner = null;
      state.pendingFocus = '#atg-editor-title';
      render();
      announce('Editor de nueva plantilla abierto.');
      return;
    }
    var entry = null;
    entries.forEach(function (e) { if (e.key === key) entry = e; });
    if (!entry) return;
    var eff = getEffective(entry);
    var role = null;
    var mode = 'inherit';
    var scope = 'override';
    var originSource = 'captain';
    var originText = 'Capitán · sesión del capitán';
    if (eff.source === 'manual' || eff.source === 'team') {
      role = eff.role;
      mode = 'custom';
      scope = eff.source === 'template' || eff.source === 'team' ? 'template' : 'override';
      originSource = eff.source === 'manual' ? 'manual' : 'template';
      originText = eff.originLong;
    } else if (eff.source === 'template' && eff.role) {
      role = eff.role;
      mode = 'custom';
      scope = 'template';
      originSource = 'template';
      originText = eff.originLong;
    }
    var baseRole = (role && role.baseRole) || entry.baseRole || 'engineer';
    var r = role ? normalizeCandidate(role) : null;
    var ed = {
      key: entry.key,
      isNew: false,
      id: entry.id,
      name: r ? (r.name || entry.label) : entry.label,
      baseRole: baseRole,
      mode: mode,
      scope: scope,
      provider: r ? r.provider : '',
      model: r ? r.model : '',
      reasoningEffort: r ? r.reasoningEffort : '',
      executionPrompt: r ? r.executionPrompt : '',
      skills: r ? r.skills.slice() : [],
      toolPolicy: r ? (r.toolPolicy || defaultPolicyForBase(baseRole)) : defaultPolicyForBase(baseRole),
      revision: entry.template && entry.template.revision != null ? entry.template.revision : null,
      originSource: originSource,
      currentOrigin: originText,
      enabled: r ? r.enabled !== false : true,
      search: '',
      skillsQuery: '',
      errors: [],
      saveError: null,
      conflict: false,
      deleteConfirm: false,
      saving: false,
      savingAction: null,
      slotLabel: entry.label
    };
    state.editor = ed;
    state.lastEditorKey = entry.key;
    state.view = 'editor';
    state.banner = null;
    state.pendingFocus = '#atg-editor-title';
    if (ed.mode === 'custom' && ed.provider && ed.model) ensureReasoning(ed.provider, ed.model);
    render();
    announce('Editor de rol ' + entry.label + ' abierto. Origen actual: ' + originText + '.');
  }
  function currentEditorEntry() {
    var ed = state.editor;
    if (!ed) return null;
    var found = null;
    getRoleEntries().forEach(function (e) { if (e.key === ed.key) found = e; });
    return found;
  }
  function filteredModels(ed) {
    var list = [];
    var q = String(ed.search || '').trim().toLowerCase();
    state.catalog.providers.forEach(function (p) {
      if (ed.provider && p.id !== ed.provider) return;
      p.models.forEach(function (m) {
        if (q) {
          var hay = (m.label + ' ' + m.id + ' ' + m.provider + ' ' + m.providerName).toLowerCase();
          if (hay.indexOf(q) === -1) return;
        }
        list.push(m);
      });
    });
    return list;
  }
  function modelOptionsHtml(ed) {
    var list = filteredModels(ed);
    var total = 0;
    state.catalog.providers.forEach(function (p) {
      if (!ed.provider || p.id === ed.provider) total += p.models.length;
    });
    if (!state.catalog.loaded) return '<div class="atg-options-empty">Catálogo de modelos cargando…</div>';
    if (state.catalog.error) return '<div class="atg-options-empty">Catálogo de modelos no disponible: ' + esc(state.catalog.error.message) + '</div>';
    if (!state.catalog.providers.length) return '<div class="atg-options-empty">El catálogo de modelos está vacío.</div>';
    if (!list.length) return '<div class="atg-options-empty">Sin modelos para «' + esc(ed.search || '') + '» en el catálogo vigente. No se sustituye automáticamente.</div>';
    return list.map(function (m) {
      var checked = normalizeModelValue(ed.model) === m.id && (!ed.provider || ed.provider === m.provider);
      return '<button type="button" class="atg-option" role="radio" aria-checked="' + (checked ? 'true' : 'false') + '" data-atg="select-model" data-provider="' + esc(m.provider) + '" data-model="' + esc(m.id) + '"' + (ed.mode === 'inherit' ? ' disabled' : '') + '>' +
        '<span>' + esc(m.label) + (checked ? ' ✓' : '') + '</span><small>' + esc(m.id) + ' · ' + esc(m.providerName) + '</small></button>';
    }).join('');
  }
  function modelCountText(ed) {
    var list = filteredModels(ed);
    var total = 0;
    state.catalog.providers.forEach(function (p) {
      if (!ed.provider || p.id === ed.provider) total += p.models.length;
    });
    if (!total) return '0 de 0';
    return list.length + ' de ' + total + (ed.provider ? ' compatibles' : ' modelos');
  }
  function effortOptionsHtml(ed) {
    var disabled = ed.mode === 'inherit';
    var html = '<button type="button" class="atg-option" role="radio" aria-checked="' + (!ed.reasoningEffort ? 'true' : 'false') + '" data-atg="select-effort" data-effort=""' + (disabled ? ' disabled' : '') + '>Heredar (vacío)</button>';
    if (ed.mode === 'inherit' || !ed.provider || !ed.model) return html;
    var opts = getEffortOptions(ed.provider, ed.model);
    if (opts === null || opts === undefined) {
      return html + '<div class="atg-options-empty">Verificando niveles de esfuerzo del modelo…</div>';
    }
    if (!opts.length) {
      return html + '<div class="atg-options-empty">El catálogo no declara niveles de esfuerzo para este modelo; solo Heredar.</div>';
    }
    return html + opts.map(function (eff) {
      var checked = ed.reasoningEffort === eff;
      return '<button type="button" class="atg-option" role="radio" aria-checked="' + (checked ? 'true' : 'false') + '" data-atg="select-effort" data-effort="' + esc(eff) + '">' + esc(effortLabel(eff)) + (checked ? ' ✓' : '') + '</button>';
    }).join('');
  }
  function skillsChipsHtml(ed) {
    if (!ed.skills.length) return '<span class="atg-note">Sin skills obligatorias (se permite ninguna).</span>';
    return ed.skills.map(function (name) {
      var info = skillInfo(name);
      var bad = !info || info.disabled;
      var suffix = !info ? ' (desconocida)' : (info.disabled ? ' (deshabilitada)' : '');
      return '<span class="atg-chip ' + (bad ? 'is-bad' : 'is-ok') + '">' + esc(name) + suffix +
        '<button type="button" data-atg="remove-skill" data-skill="' + esc(name) + '" aria-label="Quitar skill ' + esc(name) + '"' + (ed.mode === 'inherit' ? ' disabled' : '') + '>×</button></span>';
    }).join('');
  }
  function skillSuggestionsHtml(ed) {
    if (state.skills.error) return '<div class="atg-options-empty">Catálogo de skills no disponible: ' + esc(state.skills.error.message) + '</div>';
    if (!state.skills.loaded) return '<div class="atg-options-empty">Catálogo de skills cargando…</div>';
    var q = String(ed.skillsQuery || '').trim().toLowerCase();
    var list = state.skills.items.filter(function (s) {
      if (!q) return true;
      return s.name.toLowerCase().indexOf(q) !== -1 || String(s.description || '').toLowerCase().indexOf(q) !== -1;
    });
    if (!list.length) return '<div class="atg-options-empty">Sin coincidencias en /api/skills. Puedes añadir el nombre manualmente y se marcará como desconocida.</div>';
    var shown = list.slice(0, q ? 12 : 8);
    return shown.map(function (s) {
      var selected = ed.skills.indexOf(s.name) !== -1;
      var bad = !!s.disabled;
      return '<button type="button" class="atg-skill-suggestion' + (bad ? ' is-bad' : '') + '" data-atg="toggle-skill" data-skill="' + esc(s.name) + '" aria-pressed="' + (selected ? 'true' : 'false') + '"' + (ed.mode === 'inherit' ? ' disabled' : '') + '>' +
        '<span>' + (selected ? '✓ ' : '') + esc(s.name) + (bad ? ' · deshabilitada' : '') + '</span>' +
        '<small>' + esc(String(s.description || '').slice(0, 120)) + '</small></button>';
    }).join('');
  }
  function skillsHintHtml(ed) {
    if (state.skills.error) {
      return '<span class="atg-field-hint is-error">Catálogo de skills no disponible: ' + esc(state.skills.error.message) + '. No se puede validar skills; Corrige o reintenta.</span>';
    }
    var bad = ed.skills.filter(function (s) { return !isSkillValid(s); });
    if (bad.length) {
      return '<span class="atg-field-hint is-error">Skill desconocida o deshabilitada: ' + esc(bad.join(', ')) + ' → bloquea Guardar (sin sustituir).</span>';
    }
    var available = state.skills.items.filter(function (s) { return !s.disabled; }).length;
    return '<span class="atg-field-hint">' + ed.skills.length + ' seleccionada' + (ed.skills.length === 1 ? '' : 's') + ' · catálogo vivo de /api/skills (' + available + ' disponibles). Las skills obligatorias se cargan con skill_view en el turno.</span>';
  }
  function policyOptionsHtml(ed) {
    var policies = state.health.policies.slice();
    if (state.health.error) {
      return '<option value="' + esc(ed.toolPolicy) + '">' + esc(ed.toolPolicy || 'sin política') + ' (políticas no disponibles)</option>';
    }
    if (!state.health.loaded) return '<option value="">Cargando políticas…</option>';
    if (ed.toolPolicy && policies.indexOf(ed.toolPolicy) === -1) policies.push(ed.toolPolicy);
    if (!policies.length) return '<option value="">Sin políticas publicadas</option>';
    var html = '';
    if (!ed.toolPolicy) html += '<option value="">Elige una política…</option>';
    policies.forEach(function (p) {
      var unknown = state.health.loaded && state.health.policies.indexOf(p) === -1;
      html += '<option value="' + esc(p) + '"' + (p === ed.toolPolicy ? ' selected' : '') + '>' + esc(p) + (unknown ? ' (desconocida)' : '') + '</option>';
    });
    return html;
  }
  function policyHintHtml(ed) {
    if (state.health.error) {
      return '<span class="atg-field-hint is-error">No se pudieron cargar las políticas del daemon: ' + esc(state.health.error.message) + '</span>';
    }
    var unknown = ed.toolPolicy && state.health.loaded && state.health.policies.indexOf(ed.toolPolicy) === -1;
    var sum = policySummary(ed.toolPolicy);
    var html = '<span class="atg-field-hint">deny: ' + esc(sum.deny) + ' · allow: ' + esc(sum.allow) + '</span>';
    if (unknown) html += '<span class="atg-field-hint is-error">tool_policy_not_allowed: política desconocida «' + esc(ed.toolPolicy) + '». Error de validación; no se usa full por defecto.</span>';
    if (DANGER_POLICIES[ed.toolPolicy]) {
      html += '<span class="atg-field-hint is-warn">Aviso ámbar: deploy / deployer / full exige autorización expresa; asignar esta política no autoriza desplegar ni aprueba un plan.</span>';
    }
    return html;
  }
  function effectiveSummaryHtml(ed) {
    var origin = effectiveOriginForEditor(ed);
    var values;
    if (ed.mode === 'inherit') {
      var cap = captainSummary();
      values = {
        provider: cap ? (cap.provider || '—') : 'Hereda del capitán',
        model: cap ? (cap.model ? (modelDisplay(cap.provider, cap.model) || cap.model) : '—') : 'Hereda del capitán',
        effort: cap && cap.effort ? effortLabel(cap.effort) : 'Heredar',
        policy: '—',
        skills: '—'
      };
    } else {
      values = {
        provider: ed.provider || '—',
        model: ed.model ? (modelDisplay(ed.provider, ed.model) || ed.model) : 'Incompleto',
        effort: ed.reasoningEffort ? effortLabel(ed.reasoningEffort) : 'Heredar',
        policy: ed.toolPolicy || '—',
        skills: ed.skills.length ? ed.skills.join(', ') : '—'
      };
    }
    var issues = editorLiveIssues(ed);
    var availHtml;
    if (ed.mode === 'inherit') {
      availHtml = '<div class="atg-card"><div class="atg-card-title">Hereda del capitán</div>' +
        '<div class="atg-card-body">La ruta efectiva se resuelve en cada turno desde la sesión del capitán; no se guarda en la plantilla. Restablecer herencia no borra una plantilla persistente hasta que la elimines.</div></div>';
    } else if (issues.length) {
      availHtml = '<div class="atg-card is-error" data-atg-unavailable><div class="atg-card-title">No disponible</div>' +
        '<div class="atg-card-body">Causa explicada; corrige el campo marcado; sin reemplazo silencioso.</div>' +
        '<ul class="atg-card-body">' + issues.map(function (it) { return '<li>' + esc(it.message) + '</li>'; }).join('') + '</ul></div>';
    } else {
      availHtml = '<div class="atg-card"><div class="atg-card-title">Disponibilidad</div>' +
        '<div class="atg-card-body">Modelo, skills y política verificados contra el catálogo vivo y /health. Un valor ausente o desconocido bloquea el despacho; nunca se sustituye.</div></div>';
    }
    return '<div class="atg-card">' +
      '<div class="atg-card-title">Valor efectivo</div>' +
      '<dl class="atg-kv">' +
      '<dt>Proveedor</dt><dd>' + esc(values.provider) + '</dd>' +
      '<dt>Modelo</dt><dd>' + esc(values.model) + '</dd>' +
      '<dt>Esfuerzo</dt><dd>' + esc(values.effort) + '</dd>' +
      '<dt>Permisos</dt><dd>' + esc(values.policy) + '</dd>' +
      '<dt>Skills</dt><dd>' + esc(values.skills) + '</dd>' +
      '</dl>' +
      '<div class="atg-origin-line is-' + origin.cls + '" id="atg-origin-line">Origen: ' + esc(origin.text) + '</div>' +
      '<div><button type="button" class="atg-btn atg-btn-small" data-atg="reset-inherit">Restablecer herencia</button></div>' +
      '</div>' + availHtml;
  }
  function editorLiveIssues(ed) {
    var issues = [];
    if (!ed) return issues;
    if (ed.mode === 'inherit') return issues;
    if (!ed.provider && !ed.model) {
      issues.push({ field: 'route', code: 'route_incomplete', message: 'route_incomplete: elige proveedor y modelo para personalizar.' });
    } else if (!ed.provider || !ed.model) {
      issues.push({ field: 'route', code: 'route_incomplete', message: 'route_incomplete: proveedor y modelo van en par; falta uno.' });
    } else if (state.catalog.error) {
      issues.push({ field: 'model', code: 'catalog_unavailable', message: 'Catálogo de modelos no disponible: ' + state.catalog.error.message + '. No se puede validar el modelo.' });
    } else if (!state.catalog.loaded) {
      issues.push({ field: 'model', code: 'catalog_loading', message: 'Catálogo de modelos cargando; espera para validar el modelo.' });
    } else if (!findCatalogModel(ed.provider, ed.model)) {
      issues.push({ field: 'model', code: 'model_unavailable', message: 'model_unavailable: ' + ed.provider + '/' + ed.model + '. No está en el catálogo vigente; elige otro modelo; no se sustituye automáticamente.' });
    } else if (ed.reasoningEffort) {
      var opts = getEffortOptions(ed.provider, ed.model);
      if (opts && opts.indexOf(ed.reasoningEffort) === -1) {
        issues.push({ field: 'effort', code: 'effort_unsupported', message: 'Esfuerzo no soportado por el modelo: ' + ed.reasoningEffort + '. Elige un nivel compatible o Heredar.' });
      }
    }
    if (ed.skills.length) {
      if (state.skills.error) {
        issues.push({ field: 'skills', code: 'skills_catalog_unavailable', message: 'Catálogo de skills no disponible: ' + state.skills.error.message });
      } else if (state.skills.loaded) {
        var bad = ed.skills.filter(function (s) { return !isSkillValid(s); });
        if (bad.length) issues.push({ field: 'skills', code: 'skills_missing', message: 'skills_missing: ' + bad.join(', ') + ' → bloquea Guardar (sin sustituir).' });
      }
    }
    if (state.health.error) {
      issues.push({ field: 'toolPolicy', code: 'policies_unavailable', message: 'Políticas no disponibles: ' + state.health.error.message });
    } else if (!ed.toolPolicy) {
      issues.push({ field: 'toolPolicy', code: 'tool_policy_required', message: 'Elige una política de permisos.' });
    } else if (state.health.loaded && state.health.policies.indexOf(ed.toolPolicy) === -1) {
      issues.push({ field: 'toolPolicy', code: 'tool_policy_not_allowed', message: 'tool_policy_not_allowed: «' + ed.toolPolicy + '» no está publicada por el daemon; error de validación, nunca full por defecto.' });
    }
    return issues;
  }
  function renderEditor() {
    var ed = state.editor;
    var title = ed.isNew ? 'Nueva plantilla de rol' : ('Editar rol: ' + (ed.slotLabel || ed.name || ed.id));
    var modeDisabled = ed.mode === 'inherit';
    var dis = modeDisabled ? ' disabled' : '';
    var origin = effectiveOriginForEditor(ed);
    var providersHtml = '';
    if (state.catalog.error) {
      providersHtml = '<div class="atg-options-empty">Catálogo de modelos no disponible: ' + esc(state.catalog.error.message) + '</div>';
    } else if (!state.catalog.loaded) {
      providersHtml = '<div class="atg-options-empty">Catálogo de modelos cargando…</div>';
    } else if (!state.catalog.providers.length) {
      providersHtml = '<div class="atg-options-empty">El catálogo /api/models no devolvió proveedores.</div>';
    } else {
      providersHtml = state.catalog.providers.map(function (p) {
        var checked = ed.provider === p.id;
        return '<button type="button" class="atg-option" role="radio" aria-checked="' + (checked ? 'true' : 'false') + '" data-atg="select-provider" data-provider="' + esc(p.id) + '"' + dis + '>' +
          '<span>' + esc(p.name) + (checked ? ' ✓' : '') + '</span><small>' + esc(p.id) + ' · ' + p.models.length + ' modelos</small></button>';
      }).join('');
    }
    var unknownProvider = ed.provider && state.catalog.loaded && !state.catalog.error &&
      !state.catalog.providers.some(function (p) { return p.id === ed.provider; });
    if (unknownProvider) {
      providersHtml = '<div class="atg-options-empty" style="color:var(--error)">Proveedor guardado no disponible en el catálogo: ' + esc(ed.provider) + '. Elige uno vigente; no se sustituye.</div>' + providersHtml;
    }
    var selectedProvider = null;
    state.catalog.providers.forEach(function (p) { if (p.id === ed.provider) selectedProvider = p; });
    var modelHint = selectedProvider
      ? 'Solo modelos compatibles con ' + esc(selectedProvider.name) + '; el buscador filtra la lista.'
      : 'Elige un proveedor para filtrar, o busca entre todos los modelos del catálogo.';
    var effortNote = '';
    if (!modeDisabled && ed.provider && ed.model) {
      var eopts = getEffortOptions(ed.provider, ed.model);
      if (eopts && eopts.length === 0) effortNote = '<span class="atg-field-hint">El catálogo no declara niveles de esfuerzo para este modelo; solo Heredar.</span>';
      else if (eopts === null) effortNote = '<span class="atg-field-hint">Consultando niveles de esfuerzo compatibles…</span>';
      else effortNote = '<span class="atg-field-hint">Niveles publicados por el catálogo para este modelo; no se inventan niveles.</span>';
      if (ed.reasoningEffort && eopts && eopts.indexOf(ed.reasoningEffort) === -1) {
        effortNote += '<span class="atg-field-hint is-error">Esfuerzo no soportado por el modelo: ' + esc(ed.reasoningEffort) + '.</span>';
      }
    }
    var errorsHtml = '';
    if (ed.saveError) {
      errorsHtml += '<div class="atg-errors" role="alert"><div>' + esc(ed.saveError) + '</div>' +
        (ed.conflict ? '<div style="margin-top:6px"><button type="button" class="atg-btn atg-btn-small" data-atg="reload-roles">Recargar almacén y revisar</button></div>' : '') +
        '</div>';
    }
    if (ed.errors && ed.errors.length) {
      errorsHtml += '<div class="atg-errors" role="alert" id="atg-validation-errors"><div>No se guardó: revisa ' + ed.errors.length + ' error' + (ed.errors.length === 1 ? '' : 'es') + '.</div><ul>' +
        ed.errors.map(function (er) { return '<li>' + esc(er.message) + '</li>'; }).join('') + '</ul></div>';
    }
    var html = '<div class="atg-editor" data-atg-editor>';
    html += '<div class="atg-editor-head">' +
      '<h3 class="atg-editor-title" id="atg-editor-title" tabindex="-1">' + esc(title) + '</h3>' +
      '<div class="atg-editor-sub">Origen actual: <strong>' + esc(ed.currentOrigin) + '</strong>' + (ed.isNew ? '' : ' · ' + esc(ed.id) + ' · ' + esc(ed.baseRole)) + '</div>' +
      '</div>';
    html += errorsHtml;
    html += '<div class="atg-block">' +
      '<div class="atg-block-title">Modo y alcance</div>' +
      '<div class="atg-field">' +
      '<span class="atg-field-label" id="atg-mode-label">Modo</span>' +
      '<div class="atg-seg" role="group" aria-labelledby="atg-mode-label">' +
      '<button type="button" class="atg-seg-btn" data-atg="mode-inherit" aria-pressed="' + (ed.mode === 'inherit' ? 'true' : 'false') + '">Heredar del capitán</button>' +
      '<button type="button" class="atg-seg-btn is-amber" data-atg="mode-custom" aria-pressed="' + (ed.mode === 'custom' ? 'true' : 'false') + '">Personalizar' + (ed.mode === 'custom' ? ' ✓' : '') + '</button>' +
      '</div>' +
      '<div class="atg-field-hint">' + (ed.mode === 'inherit' ? 'Heredar: usa la ruta de la sesión del capitán; no requiere proveedor ni modelo fijos.' : 'Personalizar: fija proveedor, modelo, esfuerzo, prompt, skills y permisos para este rol.') + '</div>' +
      '</div>' +
      '<div class="atg-field">' +
      '<span class="atg-field-label" id="atg-scope-label">Alcance del cambio</span>' +
      '<div class="atg-seg" role="group" aria-labelledby="atg-scope-label">' +
      '<button type="button" class="atg-seg-btn is-amber" data-atg="scope-override" aria-pressed="' + (ed.scope === 'override' ? 'true' : 'false') + '">Puntual · solo este equipo' + (ed.scope === 'override' ? ' ✓' : '') + '</button>' +
      '<button type="button" class="atg-seg-btn" data-atg="scope-template" aria-pressed="' + (ed.scope === 'template' ? 'true' : 'false') + '">Persistente · plantilla' + (ed.scope === 'template' ? ' ✓' : '') + '</button>' +
      '</div>' +
      '<div class="atg-field-hint">Override puntual (Manual): no persiste ni cambia la plantilla · Persistente: guarda plantilla para próximos equipos, no altera activos.</div>' +
      '</div>' +
      '<div class="atg-row2">' +
      '<div class="atg-field"><label for="atg-name">Nombre de la plantilla *</label>' +
      '<input id="atg-name" class="atg-input" type="text" data-atg="name" maxlength="120" value="' + esc(ed.name) + '" placeholder="Ej.: Revisor Astra Low"' + dis + '></div>';
    if (ed.isNew) {
      html += '<div class="atg-field"><label for="atg-role-id">Id (estable) *</label>' +
        '<input id="atg-role-id" class="atg-input" type="text" data-atg="role-id" maxlength="64" value="' + esc(ed.id) + '" placeholder="ej.: revisor-astra-low" autocomplete="off"' + dis + '>' +
        '<span class="atg-field-hint">[a-z0-9][a-z0-9._-]{1,63}</span></div>';
      html += '<div class="atg-field"><label for="atg-base-role">Rol base</label>' +
        '<select id="atg-base-role" class="atg-select" data-atg="base-role"' + dis + '>' +
        BASE_ROLE_OPTIONS.map(function (b) { return '<option value="' + esc(b) + '"' + (b === ed.baseRole ? ' selected' : '') + '>' + esc(b) + (READONLY_BASE[b] ? ' · solo lectura sugerida' : '') + '</option>'; }).join('') +
        '</select></div>';
    } else {
      html += '<div class="atg-field"><label for="atg-name">Identidad</label>' +
        '<div class="atg-input" style="display:flex;align-items:center;opacity:.8" aria-readonly="true">' + esc(ed.id) + ' · ' + esc(ed.baseRole) + '</div></div>';
    }
    html += '</div></div>';

    html += '<div class="atg-block">' +
      '<div class="atg-block-title">Ruta del modelo · 1 Proveedor → 2 Modelo filtrado y buscable → 3 Esfuerzo compatible</div>' +
      '<div class="atg-field"><span class="atg-field-label" id="atg-provider-label">1. Proveedor</span>' +
      '<div class="atg-provider-list" role="radiogroup" aria-labelledby="atg-provider-label">' + providersHtml + '</div></div>' +
      '<div class="atg-field"><label for="atg-model-search">2. Modelo (filtrado)</label>' +
      '<div class="atg-model-search-row">' +
      '<input id="atg-model-search" class="atg-input" type="search" data-atg="model-search" autocomplete="off" placeholder="Buscar modelo…" value="' + esc(ed.search || '') + '"' + dis + '>' +
      '<span class="atg-model-count" id="atg-model-count">' + esc(modelCountText(ed)) + '</span></div>' +
      '<div class="atg-options atg-options-scroll" id="atg-model-list" role="radiogroup" aria-label="Modelo">' + modelOptionsHtml(ed) + '</div>' +
      '<div class="atg-field-hint">' + modelHint + '</div></div>' +
      '<div class="atg-field"><span class="atg-field-label" id="atg-effort-label">3. Esfuerzo compatible</span>' +
      '<div class="atg-options" id="atg-effort-options" role="radiogroup" aria-labelledby="atg-effort-label">' + effortOptionsHtml(ed) + '</div>' +
      effortNote + '</div>' +
      '</div>';

    html += '<div class="atg-block">' +
      '<div class="atg-block-title">Instrucciones, skills y permisos</div>' +
      '<div class="atg-field"><label for="atg-prompt">4. Instrucciones del rol (prompt)</label>' +
      '<textarea id="atg-prompt" class="atg-textarea" data-atg="prompt" placeholder="Ejemplo: revisa en solo lectura; carga las skills y no edites archivos."' + dis + '>' + esc(ed.executionPrompt) + '</textarea>' +
      '<div class="atg-field-hint">Se antepone al override del turno; la instrucción específica del miembro se agrega después y nunca borra el encargo del rol.</div></div>' +
      '<div class="atg-field"><span class="atg-field-label" id="atg-skills-label">5. Skills obligatorias</span>' +
      '<div class="atg-chip-list" id="atg-skill-chips">' + skillsChipsHtml(ed) + '</div>' +
      '<div class="atg-model-search-row">' +
      '<input id="atg-skill-search" class="atg-input" type="search" data-atg="skill-search" autocomplete="off" aria-labelledby="atg-skills-label" placeholder="Buscar skill en el catálogo…" value="' + esc(ed.skillsQuery || '') + '"' + dis + '>' +
      '<button type="button" class="atg-btn atg-btn-small" data-atg="add-skill-raw"' + dis + '>Añadir</button></div>' +
      '<div class="atg-skills-suggestions" id="atg-skill-suggestions" role="group" aria-label="Sugerencias de skills">' + skillSuggestionsHtml(ed) + '</div>' +
      '<span class="atg-field-hint" id="atg-skills-hint">' + skillsHintHtml(ed) + '</span></div>' +
      '<div class="atg-field"><label for="atg-tool-policy">6. Permisos (toolPolicy)</label>' +
      '<select id="atg-tool-policy" class="atg-select" data-atg="tool-policy"' + dis + '>' + policyOptionsHtml(ed) + '</select>' +
      '<div id="atg-policy-hint">' + policyHintHtml(ed) + '</div>' +
      '<span class="atg-field-hint">El catálogo de políticas lo publica /health del daemon; un id desconocido es error de validación, jamás full por defecto.</span></div>' +
      '</div>';

    html += '<div id="atg-effective-wrap" class="atg-effective">' + effectiveSummaryHtml(ed) + '</div>';
    html += '<p class="atg-editor-note">Foco visible 2px por campo; orden de tabulación: Proveedor → Modelo → Esfuerzo → Prompt → Skills → Permisos → Acciones; Esc cancela sin guardar.</p>';
    html += '<div class="atg-actions" role="group" aria-label="Acciones del editor">' +
      '<button type="button" class="atg-btn" data-atg="cancel-editor">Cancelar</button>' +
      '<button type="button" class="atg-btn atg-btn-accent" data-atg="save-override"' + (state.saving ? ' disabled' : '') + '>' + (state.saving && ed.savingAction === 'override' ? 'Guardando…' : 'Guardar override') + '</button>' +
      '<button type="button" class="atg-btn atg-btn-primary" data-atg="save-template"' + (state.saving ? ' disabled' : '') + '>' + (state.saving && ed.savingAction === 'template' ? 'Guardando…' : 'Guardar plantilla') + '</button>' +
      '<span class="atg-actions-spacer"></span>' +
      '<button type="button" class="atg-btn" data-atg="review">Revisar plan</button>' +
      '</div>';
    html += '<p class="atg-editor-note">Cancelar vuelve sin cambios · Guardar override: aplica al borrador nativo vinculado (no persiste en roles.json) · Guardar plantilla: próximos equipos, no altera activos.</p>';
    if (!ed.isNew && ed.revision != null) {
      if (ed.deleteConfirm) {
        html += '<div class="atg-banner is-warn" role="alert"><div class="atg-banner-text">¿Eliminar la plantilla «' + esc(ed.name || ed.id) + '»? El rol volverá a heredar del capitán en próximos equipos; los equipos activos no cambian.</div>' +
          '<div class="atg-banner-actions"><button type="button" class="atg-btn atg-btn-small atg-btn-danger" data-atg="confirm-delete">Sí, eliminar</button>' +
          '<button type="button" class="atg-btn atg-btn-small" data-atg="cancel-delete">No</button></div></div>';
      } else {
        html += '<div class="atg-list-actions"><button type="button" class="atg-btn atg-btn-danger" data-atg="delete-template">Eliminar plantilla del almacén</button></div>';
      }
    }
    html += '</div>';
    return html;
  }
  function refreshEditorDerived() {
    var ed = state.editor;
    if (!ed || state.view !== 'editor') return;
    var effWrap = document.getElementById('atg-effective-wrap');
    if (effWrap) effWrap.innerHTML = effectiveSummaryHtml(ed);
    var effortBox = document.getElementById('atg-effort-options');
    if (effortBox) effortBox.innerHTML = effortOptionsHtml(ed);
    var chips = document.getElementById('atg-skill-chips');
    if (chips) chips.innerHTML = skillsChipsHtml(ed);
    var sug = document.getElementById('atg-skill-suggestions');
    if (sug) sug.innerHTML = skillSuggestionsHtml(ed);
    var sh = document.getElementById('atg-skills-hint');
    if (sh) sh.innerHTML = skillsHintHtml(ed);
    var ph = document.getElementById('atg-policy-hint');
    if (ph) ph.innerHTML = policyHintHtml(ed);
  }
  function updateModelListUI() {
    var ed = state.editor;
    if (!ed) return;
    var list = document.getElementById('atg-model-list');
    if (list) list.innerHTML = modelOptionsHtml(ed);
    var count = document.getElementById('atg-model-count');
    if (count) count.textContent = modelCountText(ed);
  }
  function updateSkillSuggestionsUI() {
    var ed = state.editor;
    if (!ed) return;
    var sug = document.getElementById('atg-skill-suggestions');
    if (sug) sug.innerHTML = skillSuggestionsHtml(ed);
  }

  function validateEditor(ed, action) {
    var errs = [];
    if (!ed) return errs;
    if (action === 'template' && ed.mode === 'inherit') {
      errs.push({ field: 'mode', code: 'template_requires_custom', message: 'Una plantilla persistente necesita «Personalizar» con proveedor y modelo. Para heredar del capitán usa «Guardar override».' });
      return errs;
    }
    if (ed.mode === 'inherit') {
      // Override de herencia: solo se conserva en el borrador, sin campos obligatorios.
      return errs;
    }
    var name = String(ed.name || '').trim();
    if (!name) errs.push({ field: 'name', code: 'name_required', message: 'El nombre de la plantilla es obligatorio.' });
    if (name.length > 120) errs.push({ field: 'name', code: 'name_too_long', message: 'El nombre supera 120 caracteres.' });
    var id = String(ed.id || '').trim();
    if (!/^[a-z0-9][a-z0-9._-]{1,63}$/.test(id)) {
      errs.push({ field: 'id', code: 'invalid_id', message: 'Id inválido: usa [a-z0-9][a-z0-9._-]{1,63} (ej.: revisor-astra-low).' });
    }
    if (!ed.provider && !ed.model) {
      errs.push({ field: 'route', code: 'route_incomplete', message: 'route_incomplete: elige proveedor y modelo (o Heredar del capitán).' });
    } else if (!ed.provider || !ed.model) {
      errs.push({ field: 'route', code: 'route_incomplete', message: 'route_incomplete: proveedor y modelo deben guardarse como par.' });
    } else if (state.catalog.error) {
      errs.push({ field: 'model', code: 'catalog_unavailable', message: 'Catálogo de modelos no disponible: no se puede validar el modelo.' });
    } else if (!state.catalog.loaded) {
      errs.push({ field: 'model', code: 'catalog_loading', message: 'Catálogo de modelos cargando; espera un momento.' });
    } else if (!findCatalogModel(ed.provider, ed.model)) {
      errs.push({ field: 'model', code: 'model_unavailable', message: 'model_unavailable: ' + ed.provider + '/' + ed.model + '. Elige un modelo del catálogo vigente; no se sustituye.' });
    } else if (ed.reasoningEffort) {
      var eopts = getEffortOptions(ed.provider, ed.model);
      if (!eopts || eopts.indexOf(ed.reasoningEffort) === -1) {
        errs.push({ field: 'effort', code: 'effort_unsupported', message: 'Esfuerzo no compatible con el modelo: ' + ed.reasoningEffort + '.' });
      }
    }
    if (ed.skills && ed.skills.length) {
      if (state.skills.error) {
        errs.push({ field: 'skills', code: 'skills_catalog_unavailable', message: 'Catálogo de skills no disponible: no se puede validar skills.' });
      } else if (state.skills.loaded) {
        var unknown = ed.skills.filter(function (s) { return !skillInfo(s); });
        var disabled = ed.skills.filter(function (s) { var i = skillInfo(s); return i && i.disabled; });
        if (unknown.length) errs.push({ field: 'skills', code: 'skills_missing', message: 'skills_missing: ' + unknown.join(', ') + ' (skill desconocida; bloquea Guardar, sin sustituir).' });
        if (disabled.length) errs.push({ field: 'skills', code: 'skills_disabled', message: 'skills_disabled: ' + disabled.join(', ') + ' (skill deshabilitada; bloquea Guardar, sin sustituir).' });
      }
    }
    if (state.health.error) {
      errs.push({ field: 'toolPolicy', code: 'policies_unavailable', message: 'No se pudieron cargar las políticas publicadas por /health.' });
    } else if (!ed.toolPolicy) {
      errs.push({ field: 'toolPolicy', code: 'tool_policy_required', message: 'Elige una política de permisos.' });
    } else if (state.health.loaded && state.health.policies.indexOf(ed.toolPolicy) === -1) {
      errs.push({ field: 'toolPolicy', code: 'tool_policy_not_allowed', message: 'tool_policy_not_allowed: política desconocida «' + ed.toolPolicy + '»; nunca se usa full por defecto.' });
    }
    var secretBlob = [name, ed.executionPrompt || '', (ed.skills || []).join(' '), ed.provider || '', ed.model || ''].join('\n');
    if (/[\w.+-]+@[\w-]+\.[\w.-]+/.test(secretBlob) || /\bsk-[A-Za-z0-9_-]{12,}\b/.test(secretBlob) || /\bBearer\s+[A-Za-z0-9._-]{12,}\b/.test(secretBlob) || /\b(?:api[_-]?key|password|secret)\s*[:=]\s*\S+/i.test(secretBlob)) {
      errs.push({ field: 'secret', code: 'secret_not_allowed', message: 'No guardes secretos, tokens, claves ni correos en una plantilla.' });
    }
    return errs;
  }
  function candidateFromEditor(ed) {
    var candidate = normalizeCandidate({
      id: ed.id,
      name: ed.name,
      baseRole: ed.baseRole,
      provider: ed.mode === 'inherit' ? '' : ed.provider,
      model: ed.mode === 'inherit' ? '' : ed.model,
      reasoningEffort: ed.mode === 'inherit' ? '' : ed.reasoningEffort,
      executionPrompt: ed.mode === 'inherit' ? '' : ed.executionPrompt,
      skills: ed.mode === 'inherit' ? [] : ed.skills,
      toolPolicy: ed.mode === 'inherit' ? defaultPolicyForBase(ed.baseRole) : ed.toolPolicy,
      enabled: true
    });
    if (ed.revision != null) candidate.revision = ed.revision;
    return candidate;
  }
  function describeApiError(err) {
    var code = err && err.code ? err.code : '';
    var msg = err && err.message ? err.message : 'Error desconocido';
    if (code === 'revision_conflict' || (err && err.status === 409)) {
      return 'Conflicto de revisión (revision_conflict): otra pestaña o proceso guardó esta plantilla. Recarga el almacén y vuelve a intentar.';
    }
    if (code === 'tool_policy_not_allowed' || (err && err.status === 403)) {
      return 'Política no permitida (' + (code || '403') + '): ' + msg;
    }
    if (code === 'roles_store_unreadable' || (err && err.status === 503)) {
      return 'Almacén de roles no legible (roles_store_unreadable): ' + msg;
    }
    if (code === 'route_incomplete') return 'Ruta incompleta (route_incomplete): ' + msg;
    if (code === 'secret_not_allowed') return 'No se permiten secretos ni correos en la plantilla: ' + msg;
    if (err && err.status) return 'Error ' + (code ? code + ' · ' : '') + err.status + ': ' + msg;
    return msg;
  }
  function mapValidationErrors(respErrors) {
    return (respErrors || []).map(function (e) {
      return {
        field: e.field || '',
        code: e.code || 'invalid',
        message: (e.code ? e.code + ': ' : '') + (e.message || 'Valor inválido')
      };
    });
  }
  function entryForEditor(ed) {
    var found = null;
    if (!ed) return null;
    getRoleEntries().forEach(function (e) { if (e.key === ed.key) found = e; });
    return found;
  }
  function saveOverride() {
    var ed = state.editor;
    if (!ed || state.saving) return;
    ed.errors = validateEditor(ed, 'override');
    ed.saveError = null;
    if (ed.errors.length) {
      render();
      announce('Hay errores de validación; el override no se guardó.');
      return;
    }
    if (state.native.supported) {
      var team = linkedNativeTeam();
      if (!team) {
        ed.errors = [{ field: 'native', code: 'native_draft_required', message: 'native_draft_required: no hay borrador de equipo nativo (staged) en esta sesión/espacio. Crea o deja un plan en borrador en Agent Teams, o usa «Guardar plantilla».' }];
        render();
        announce('Sin borrador nativo vinculado; el override no se guardó.');
        return;
      }
      var entry = entryForEditor(ed);
      var member = nativeMemberFor(entry, team);
      if (!entry || !member) {
        ed.errors = [{ field: 'native', code: 'native_member_missing', message: 'native_member_missing: el borrador «' + (team.name || team.id) + '» no tiene un miembro para este rol; decláralo en el plan nativo antes de guardar el override o usa «Guardar plantilla».' }];
        render();
        announce('El borrador nativo no tiene miembro para este rol; no se guardó.');
        return;
      }
      state.saving = true;
      ed.saving = true;
      ed.savingAction = 'override';
      render();
      var payload = {
        teamId: team.id,
        workspace: team.workspace || currentWorkspace() || '',
        sessionId: team.captainSessionId || currentSessionId() || '',
        name: member.name,
        role: member.role || ed.baseRole || ''
      };
      if (ed.mode === 'inherit') {
        payload.provider = '';
        payload.model = '';
        payload.reasoningEffort = '';
        payload.executionPrompt = '';
        payload.roleTemplateId = '';
        payload.skills = [];
      } else {
        var cand = candidateFromEditor(ed);
        payload.provider = cand.provider;
        payload.model = cand.model;
        payload.reasoningEffort = cand.reasoningEffort || '';
        payload.executionPrompt = cand.executionPrompt || '';
        payload.toolPolicy = cand.toolPolicy || defaultPolicyForBase(ed.baseRole);
        if (member.roleTemplateId || (entry.template && entry.template.id)) {
          payload.roleTemplateId = member.roleTemplateId || entry.template.id;
        }
        payload.skills = (cand.skills || []).slice();
      }
      return request(apiBase() + '/api/v1/member/update', { method: 'POST', body: payload, timeoutMs: 15000 }).then(function (resp) {
        if (resp && resp.ok === false) {
          var err = new Error((resp.error && resp.error.message) || 'member/update rechazado');
          err.code = resp.error && resp.error.code;
          throw err;
        }
        if (ed.mode === 'inherit') {
          writeNativeOverrideCache(team.id, member.name, null);
          state.inheritFlags[ed.key] = true;
        } else {
          delete state.inheritFlags[ed.key];
          writeNativeOverrideCache(team.id, member.name, {
            provider: payload.provider,
            model: payload.model,
            reasoningEffort: payload.reasoningEffort || '',
            executionPrompt: payload.executionPrompt || '',
            skills: payload.skills.slice(),
            toolPolicy: payload.toolPolicy
          });
        }
        delete state.overrides[ed.key];
        delete state.pendingTemplates[ed.key];
        state.editor = null;
        state.view = 'list';
        return loadNativeDrafts().then(function () {
          state.saving = false;
          state.banner = {
            type: 'ok',
            message: 'Override guardado en borrador nativo «' + (team.name || team.id) + '»: ' + (ed.slotLabel || ed.name || ed.id) + ' · Manual · override puntual (solo este equipo; no persiste en roles.json ni en el almacén de plantillas).'
          };
          state.pendingFocus = '#atg-list-title';
          render();
          announce(state.banner.message);
        });
      }).catch(function (e) {
        state.saving = false;
        ed.saving = false;
        ed.savingAction = null;
        ed.errors = [{ field: 'native', code: (e && e.code) || 'native_draft_save_failed', message: 'No se pudo guardar en el borrador nativo: ' + (e && e.message ? e.message : String(e)) }];
        render();
        announce('Error al guardar el override en el borrador nativo.');
      });
    }
    if (ed.mode === 'inherit') {
      state.inheritFlags[ed.key] = true;
      delete state.overrides[ed.key];
      delete state.pendingTemplates[ed.key];
      state.editor = null;
      state.view = 'list';
      state.banner = { type: 'ok', message: 'Herencia del capitán restablecida para este equipo (override puntual local sin borrador nativo; no persiste en roles.json).' };
      state.pendingFocus = '#atg-list-title';
      render();
      announce(state.banner.message);
      return;
    }
    var candidate = candidateFromEditor(ed);
    state.overrides[ed.key] = candidate;
    delete state.inheritFlags[ed.key];
    delete state.pendingTemplates[ed.key];
    state.editor = null;
    state.view = 'list';
    state.banner = { type: 'ok', message: 'Override guardado: ' + (ed.slotLabel || ed.name || ed.id) + ' · Manual · override puntual (solo este borrador local sin equipo nativo; no persiste ni se guardó en roles.json).' };
    state.pendingFocus = '#atg-list-title';
    render();
    announce(state.banner.message);
  }
  function saveTemplate() {
    var ed = state.editor;
    if (!ed || state.saving) return;
    if (ed.mode === 'inherit') {
      ed.errors = validateEditor(ed, 'template');
      render();
      announce('Una plantilla persistente necesita Personalizar con proveedor y modelo.');
      return;
    }
    state.saving = true;
    ed.saving = true;
    ed.savingAction = 'template';
    ed.errors = [];
    ed.saveError = null;
    ed.conflict = false;
    render();
    var chain = Promise.resolve();
    if (ed.provider && ed.model) chain = ensureReasoning(ed.provider, ed.model);
    chain.then(function () {
      ed.errors = validateEditor(ed, 'template');
      if (ed.errors.length) {
        state.saving = false;
        ed.saving = false;
        ed.savingAction = null;
        render();
        announce('Hay errores de validación; no se guardó la plantilla.');
        return null;
      }
      var candidate = candidateFromEditor(ed);
      var id = ed.id;
      return request(apiBase() + '/api/v1/roles/validate', { method: 'POST', body: candidate }).then(function (val) {
        if (val && val.ok === false) {
          ed.errors = mapValidationErrors(val.errors);
          state.saving = false;
          ed.saving = false;
          ed.savingAction = null;
          render();
          announce('Validación del daemon rechazada; no se guardó la plantilla.');
          return null;
        }
        var body = (val && val.role) ? Object.assign({}, val.role) : candidate;
        body.id = id;
        if (ed.revision != null) body.revision = ed.revision;
        return request(apiBase() + '/api/v1/roles/' + encodeURIComponent(id), { method: 'PUT', body: body }).then(function (resp) {
          var savedRole = (resp && resp.role) ? resp.role : Object.assign({}, body, { revision: resp && resp.revision });
          if (!savedRole.id) savedRole.id = id;
          upsertRole(savedRole);
          delete state.overrides[ed.key];
          delete state.inheritFlags[ed.key];
          delete state.pendingTemplates[ed.key];
          state.saving = false;
          ed.saving = false;
          ed.savingAction = null;
          state.editor = null;
          state.view = 'list';
          var rev = savedRole.revision != null ? savedRole.revision : (resp && resp.revision);
          state.banner = {
            type: 'ok',
            message: 'Plantilla «' + (savedRole.name || ed.name) + '» guardada' + (rev != null ? ' (revisión ' + rev + ')' : '') + '. Rige próximos equipos; no altera equipos activos.'
          };
          state.pendingFocus = '#atg-list-title';
          render();
          announce(state.banner.message);
          return null;
        });
      }).catch(function (e) {
        state.saving = false;
        ed.saving = false;
        ed.savingAction = null;
        ed.conflict = !!(e && (e.status === 409 || e.code === 'revision_conflict'));
        ed.saveError = describeApiError(e);
        render();
        announce('Error al guardar la plantilla: ' + ed.saveError);
      });
    });
  }
  function reloadRolesForEditor() {
    state.banner = null;
    loadRoles(true).then(function () {
      if (state.rolesError) {
        state.banner = { type: 'error', message: 'No se pudo recargar el almacén: ' + state.rolesError.message };
        render();
        return;
      }
      var ed = state.editor;
      if (ed && !ed.isNew) {
        var tpl = null;
        state.roles.forEach(function (r) { if (r && r.id === ed.id) tpl = r; });
        if (tpl) {
          ed.revision = tpl.revision != null ? tpl.revision : null;
          ed.conflict = false;
          ed.saveError = null;
          state.banner = { type: 'info', message: 'Almacén recargado: «' + (tpl.name || tpl.id) + '» está en revisión ' + (tpl.revision != null ? tpl.revision : '—') + '. Revisa tus cambios y vuelve a intentar.' };
        }
      }
      render();
    });
  }
  function deleteTemplate() {
    var ed = state.editor;
    if (!ed || state.saving) return;
    if (ed.isNew) return;
    state.saving = true;
    ed.saving = true;
    ed.saveError = null;
    render();
    request(apiBase() + '/api/v1/roles/' + encodeURIComponent(ed.id), { method: 'DELETE' }).then(function () {
      var removedId = ed.id;
      var removedKey = ed.key;
      state.roles = state.roles.filter(function (r) { return !(r && r.id === removedId); });
      delete state.overrides[removedKey];
      delete state.inheritFlags[removedKey];
      delete state.pendingTemplates[removedKey];
      state.saving = false;
      ed.saving = false;
      state.editor = null;
      state.view = 'list';
      state.banner = { type: 'ok', message: 'Plantilla «' + (ed.name || ed.id) + '» eliminada del almacén. Los equipos activos no cambian.' };
      state.pendingFocus = '#atg-list-title';
      render();
      announce(state.banner.message);
    }).catch(function (e) {
      if (e && e.status === 404) {
        state.roles = state.roles.filter(function (r) { return !(r && r.id === ed.id); });
        state.saving = false;
        ed.saving = false;
        state.editor = null;
        state.view = 'list';
        state.banner = { type: 'info', message: 'La plantilla ya no existía en el almacén (404); se quitó de la vista.' };
        state.pendingFocus = '#atg-list-title';
        render();
        return;
      }
      state.saving = false;
      ed.saving = false;
      ed.saveError = describeApiError(e);
      render();
      announce('Error al eliminar la plantilla: ' + ed.saveError);
    });
  }

  /* ── eventos ────────────────────────────────────────────────────────── */
  function switchVariant(v) {
    state.variant = v;
    state.view = v === 'B' ? 'templates' : 'list';
    state.banner = null;
    state.pendingFocus = v === 'B' ? '[data-atg="tab-b"]' : '[data-atg="tab-a"]';
    render();
    announce(v === 'B' ? 'Variante B: plantillas de equipo.' : 'Variante A: configuración por rol.');
  }
  function handleRootClick(ev) {
    var target = ev.target;
    var btn = target && target.closest ? target.closest('[data-atg]') : null;
    if (!btn) return;
    var act = btn.getAttribute('data-atg');
    if (!act) return;
    var ed = state.editor;
    if (act === 'tab-a') { switchVariant('A'); return; }
    if (act === 'tab-b') { switchVariant('B'); return; }
    if (act === 'refresh') { refreshAll(); return; }
    if (act === 'select-native-draft') {
      var tid = btn.getAttribute('data-team-id');
      if (tid) {
        state.native.linkedTeamId = tid;
        delete state.overrides[ed ? ed.key : ''];
        render();
        var linked = linkedNativeTeam();
        announce('Borrador nativo vinculado: ' + (linked ? (linked.name || linked.id) : tid) + '. Guardar override se aplicará a este equipo.');
      }
      return;
    }
    if (act === 'retry-load') { state.panelLoaded = false; state.loading = false; loadAgentTeamsPanel(true); return; }
    if (act === 'dismiss-banner') { state.banner = null; render(); return; }
    if (act === 'reload-roles') { reloadRolesForEditor(); return; }
    if (act === 'new-role') { openEditor(null, { isNew: true }); return; }
    if (act === 'edit-role' || act === 'edit-exception') { openEditor(btn.getAttribute('data-key')); return; }
    if (act === 'back-list') { state.view = 'list'; state.variant = 'A'; state.banner = null; state.pendingFocus = '#atg-list-title'; render(); announce('Volviste a la configuración por rol.'); return; }
    if (act === 'review') { state.view = 'review'; state.variant = 'A'; state.banner = null; state.pendingFocus = '#atg-review-title'; render(); announce('Revisión de plan abierta.'); return; }
    if (act === 'select-template') {
      state.selectedTemplateId = btn.getAttribute('data-id') || 'estandar';
      state.teamSelectedManually = true;
      state.confirmDeleteTeamId = null;
      state.view = 'templates';
      state.pendingFocus = '[data-atg="select-template"][data-id="' + state.selectedTemplateId + '"]';
      render();
      announce('Plantilla ' + selectedTeamTemplate().name + ' seleccionada en la vista previa.');
      return;
    }
    if (act === 'apply-template') { applySelectedTemplate(); return; }
    if (act === 'new-team-template') { openTeamEditor(null); return; }
    if (act === 'edit-team-template') { openTeamEditor(btn.getAttribute('data-id')); return; }
    if (act === 'delete-team-template') { state.confirmDeleteTeamId = btn.getAttribute('data-id'); render(); return; }
    if (act === 'cancel-delete-team') { state.confirmDeleteTeamId = null; render(); return; }
    if (act === 'confirm-delete-team') { deleteSavedTeamTemplate(btn.getAttribute('data-id')); return; }
    if (act === 'cancel-team-editor') { state.teamEditor = null; state.view = 'templates'; state.variant = 'B'; state.pendingFocus = '#atg-templates-title'; render(); return; }
    if (act === 'save-team-template') { saveTeamEditor(); return; }
    if (act === 'edit-template-role') { openEditor(btn.getAttribute('data-key')); return; }
    if (act === 'cancel-applied') {
      if (state.appliedSnapshot) {
        state.overrides = Object.assign({}, state.appliedSnapshot.overrides);
        state.inheritFlags = Object.assign({}, state.appliedSnapshot.inheritFlags);
        state.pendingTemplates = Object.assign({}, state.appliedSnapshot.pendingTemplates);
        state.appliedSnapshot = null;
      }
      state.appliedError = null;
      state.view = 'templates';
      state.variant = 'B';
      state.banner = { type: 'info', message: 'Aplicación cancelada: el borrador volvió a como estaba antes de aplicar. No se guardó nada.' };
      state.pendingFocus = '#atg-templates-title';
      render();
      announce(state.banner.message);
      return;
    }
    if (act === 'save-applied') { saveAppliedTeam(); return; }
    if (act === 'applied-to-editor') {
      var keyToEdit = null;
      var pendingKeys = Object.keys(state.pendingTemplates);
      if (pendingKeys.length) keyToEdit = pendingKeys[0];
      if (!keyToEdit) {
        var entries = getRoleEntries();
        for (var i = 0; i < entries.length; i++) { if (getEffective(entries[i]).source === 'template') { keyToEdit = entries[i].key; break; } }
        if (!keyToEdit && entries.length) keyToEdit = entries[0].key;
      }
      if (keyToEdit) openEditor(keyToEdit);
      return;
    }
    if (!ed && (act !== 'review' && act !== 'refresh' && act.indexOf('tab-') !== 0)) return;
    if (act === 'mode-inherit') { ed.mode = 'inherit'; ed.errors = []; ed.saveError = null; state.pendingFocus = '[data-atg="mode-inherit"]'; refreshEditorDerived(); render(); announce('Modo: heredar del capitán.'); return; }
    if (act === 'mode-custom') { ed.mode = 'custom'; ed.errors = []; ed.saveError = null; state.pendingFocus = '[data-atg="mode-custom"]'; refreshEditorDerived(); render(); announce('Modo: personalizar campos del rol.'); return; }
    if (act === 'scope-override') { ed.scope = 'override'; ed.saveError = null; render(); announce('Alcance: puntual, solo este equipo; no persiste.'); return; }
    if (act === 'scope-template') { ed.scope = 'template'; ed.saveError = null; render(); announce('Alcance: persistente, plantilla para próximos equipos.'); return; }
    if (act === 'select-provider') {
      ed.provider = normalizeProviderValue(btn.getAttribute('data-provider'));
      var pinned = findCatalogModel(ed.provider, ed.model);
      if (!pinned) { ed.model = ''; ed.reasoningEffort = ''; }
      ed.errors = [];
      ed.saveError = null;
      state.pendingFocus = '[data-atg="select-provider"][data-provider="' + ed.provider + '"]';
      refreshEditorDerived();
      render();
      return;
    }
    if (act === 'select-model') {
      ed.provider = normalizeProviderValue(btn.getAttribute('data-provider'));
      ed.model = normalizeModelValue(btn.getAttribute('data-model'));
      var opts = getEffortOptions(ed.provider, ed.model);
      if (ed.reasoningEffort && opts && opts.indexOf(ed.reasoningEffort) === -1) ed.reasoningEffort = '';
      ed.errors = [];
      ed.saveError = null;
      ensureReasoning(ed.provider, ed.model);
      state.pendingFocus = '[data-atg="select-model"][data-provider="' + esc(ed.provider) + '"][data-model="' + esc(ed.model) + '"]';
      refreshEditorDerived();
      render();
      announce('Modelo seleccionado: ' + modelDisplay(ed.provider, ed.model) + ' · ' + ed.provider + ' · esfuerzo ' + effortLabel(ed.reasoningEffort));
      return;
    }
    if (act === 'select-effort') {
      ed.reasoningEffort = String(btn.getAttribute('data-effort') || '');
      ed.errors = [];
      ed.saveError = null;
      render();
      focusByAtg('select-effort', 'data-effort', ed.reasoningEffort);
      return;
    }
    if (act === 'toggle-skill') {
      var sname = btn.getAttribute('data-skill');
      if (!sname) return;
      var idx = ed.skills.indexOf(sname);
      if (idx === -1) ed.skills.push(sname); else ed.skills.splice(idx, 1);
      ed.skillsQuery = '';
      ed.errors = [];
      ed.saveError = null;
      state.pendingFocus = '#atg-skill-search';
      refreshEditorDerived();
      render();
      return;
    }
    if (act === 'remove-skill') {
      var rname = btn.getAttribute('data-skill');
      ed.skills = ed.skills.filter(function (x) { return x !== rname; });
      ed.errors = [];
      ed.saveError = null;
      state.pendingFocus = '#atg-skill-search';
      refreshEditorDerived();
      render();
      return;
    }
    if (act === 'add-skill-raw') {
      var raw = String(ed.skillsQuery || '').trim();
      if (raw) {
        if (ed.skills.indexOf(raw) === -1) ed.skills.push(raw);
        ed.skillsQuery = '';
        ed.errors = [];
        ed.saveError = null;
        state.pendingFocus = '#atg-skill-search';
        refreshEditorDerived();
        render();
        announce('Skill añadida: ' + raw);
      }
      return;
    }
    if (act === 'reset-inherit') {
      ed.mode = 'inherit';
      ed.provider = '';
      ed.model = '';
      ed.reasoningEffort = '';
      ed.executionPrompt = '';
      ed.skills = [];
      ed.errors = [];
      ed.saveError = null;
      state.pendingFocus = '[data-atg="reset-inherit"]';
      refreshEditorDerived();
      render();
      announce('Herencia del capitán restablecida en el borrador; pulsa Guardar override para conservarla en este equipo.');
      return;
    }
    if (act === 'cancel-editor') {
      state.editor = null;
      state.view = 'list';
      state.variant = 'A';
      state.banner = null;
      state.pendingFocus = '#atg-list-title';
      render();
      announce('Edición cancelada; no se guardó nada.');
      return;
    }
    if (act === 'save-override') { saveOverride(); return; }
    if (act === 'save-template') { saveTemplate(); return; }
    if (act === 'delete-template') { ed.deleteConfirm = true; render(); return; }
    if (act === 'cancel-delete') { ed.deleteConfirm = false; render(); return; }
    if (act === 'confirm-delete') { deleteTemplate(); return; }
  }
  function focusByAtg(act, attr, val) {
    var nodes = document.querySelectorAll('[data-atg="' + act + '"]');
    for (var i = 0; i < nodes.length; i++) {
      if (nodes[i].getAttribute(attr) === String(val)) { try { nodes[i].focus(); } catch (e) {} return; }
    }
  }
  function handleRootInput(ev) {
    var t = ev.target;
    if (!t || !t.getAttribute) return;
    var act = t.getAttribute('data-atg');
    var te = state.teamEditor;
    if (te && (act === 'team-name' || act === 'team-id' || act === 'team-desc')) {
      if (act === 'team-name') {
        te.name = t.value;
        if (te.isNew && !te.idDirty) {
          te.id = slugifyTeamId(te.name);
          var idEl = document.getElementById('atg-team-id');
          if (idEl) idEl.value = te.id;
        }
      } else if (act === 'team-id') {
        te.id = t.value;
        te.idDirty = true;
      } else if (act === 'team-desc') {
        te.description = t.value;
      }
      return;
    }
    var ed = state.editor;
    if (!ed) return;
    if (act === 'model-search') {
      ed.search = t.value;
      updateModelListUI();
      return;
    }
    if (act === 'skill-search') {
      ed.skillsQuery = t.value;
      updateSkillSuggestionsUI();
      return;
    }
    if (act === 'prompt') { ed.executionPrompt = t.value; return; }
    if (act === 'name') { ed.name = t.value; refreshEditorDerived(); return; }
    if (act === 'role-id') { ed.id = t.value; return; }
  }
  function handleRootChange(ev) {
    var t = ev.target;
    if (!t || !t.getAttribute) return;
    var act = t.getAttribute('data-atg');
    var te = state.teamEditor;
    if (te && act === 'toggle-team-role') {
      var rid = t.getAttribute('data-role-id');
      if (rid) {
        var idx = te.roleTemplateIds.indexOf(rid);
        if (t.checked && idx < 0) te.roleTemplateIds.push(rid);
        if (!t.checked && idx >= 0) te.roleTemplateIds.splice(idx, 1);
        render();
      }
      return;
    }
    var ed = state.editor;
    if (!ed) return;
    if (act === 'tool-policy') {
      ed.toolPolicy = t.value;
      ed.errors = [];
      ed.saveError = null;
      render();
      state.pendingFocus = '#atg-tool-policy';
      applyPendingFocus();
      return;
    }
    if (act === 'base-role') {
      ed.baseRole = t.value || 'engineer';
      if (!ed.toolPolicy || !hasPolicy(ed.toolPolicy)) ed.toolPolicy = defaultPolicyForBase(ed.baseRole);
      render();
      return;
    }
  }
  function handleRootKeydown(ev) {
    var t = ev.target;
    var ed = state.editor;
    if (ev.key === 'Enter' && t && t.getAttribute && t.getAttribute('data-atg') === 'skill-search' && ed) {
      ev.preventDefault();
      var raw = String(ed.skillsQuery || '').trim();
      if (raw) {
        if (ed.skills.indexOf(raw) === -1) ed.skills.push(raw);
        ed.skillsQuery = '';
        ed.errors = [];
        ed.saveError = null;
        state.pendingFocus = '#atg-skill-search';
        refreshEditorDerived();
        render();
      }
      return;
    }
    if (t && t.closest) {
      var tab = t.closest('.atg-tab');
      if (tab && (ev.key === 'ArrowRight' || ev.key === 'ArrowLeft' || ev.key === 'Home' || ev.key === 'End')) {
        ev.preventDefault();
        var targetId = ev.key === 'ArrowRight' || ev.key === 'End' ? 'B' : 'A';
        switchVariant(targetId);
        var tabSel = targetId === 'B' ? '[data-atg="tab-b"]' : '[data-atg="tab-a"]';
        var el = document.querySelector(tabSel);
        if (el) { try { el.focus(); } catch (e) {} }
        return;
      }
      var group = t.closest('[role="radiogroup"]');
      if (group && (ev.key === 'ArrowRight' || ev.key === 'ArrowDown' || ev.key === 'ArrowLeft' || ev.key === 'ArrowUp')) {
        var items = Array.prototype.slice.call(group.querySelectorAll('button[role="radio"]:not([disabled])'));
        if (!items.length) return;
        var idx = items.indexOf(t);
        if (idx === -1) return;
        ev.preventDefault();
        var dir = (ev.key === 'ArrowRight' || ev.key === 'ArrowDown') ? 1 : -1;
        var next = items[(idx + dir + items.length) % items.length];
        next.focus();
        next.click();
        return;
      }
    }
  }
  function handleDocumentKeydown(ev) {
    if (ev.key !== 'Escape') return;
    var pane = document.getElementById('settingsPaneAgentTeams');
    if (!pane || !pane.classList.contains('active')) return;
    var t = ev.target;
    if (t && t.closest && t.closest('[role="dialog"], .modal, .modal-overlay')) return;
    // Evita que el manejador global de Esc de boot.js cierre Ajustes cuando
    // Esc solo debía cancelar/volver dentro de la pestaña Agent Teams.
    var handled = false;
    if (state.view === 'editor') {
      ev.preventDefault();
      handled = true;
      state.editor = null;
      state.view = 'list';
      state.variant = 'A';
      state.banner = null;
      state.pendingFocus = '#atg-list-title';
      render();
      announce('Edición cancelada con Esc; no se guardó nada.');
    } else if (state.view === 'review') {
      ev.preventDefault();
      handled = true;
      state.view = 'list';
      state.pendingFocus = '#atg-list-title';
      render();
      announce('Revisión cerrada; volviste al borrador.');
    } else if (state.view === 'templates') {
      ev.preventDefault();
      handled = true;
      state.view = 'list';
      state.variant = 'A';
      state.pendingFocus = '#atg-list-title';
      render();
      announce('Volviste a la variante A.');
    } else if (state.view === 'applied') {
      ev.preventDefault();
      handled = true;
      if (state.appliedSnapshot) {
        state.overrides = Object.assign({}, state.appliedSnapshot.overrides);
        state.inheritFlags = Object.assign({}, state.appliedSnapshot.inheritFlags);
        state.pendingTemplates = Object.assign({}, state.appliedSnapshot.pendingTemplates);
        state.appliedSnapshot = null;
      }
      state.appliedError = null;
      state.view = 'templates';
      state.variant = 'B';
      state.pendingFocus = '#atg-templates-title';
      render();
      announce('Aplicación descartada con Esc; no se guardó nada.');
    }
    if (handled) {
      ev.stopPropagation();
      if (typeof ev.stopImmediatePropagation === 'function') ev.stopImmediatePropagation();
    }
  }
  function bindListeners() {
    if (state.listenersBound) return;
    var root = document.getElementById(ROOT_ID);
    if (!root) return;
    state.listenersBound = true;
    root.addEventListener('click', handleRootClick);
    root.addEventListener('input', handleRootInput);
    root.addEventListener('change', handleRootChange);
    root.addEventListener('keydown', handleRootKeydown);
    document.addEventListener('keydown', handleDocumentKeydown);
  }

  /* ── API pública para panels.js / pruebas ───────────────────────────── */
  window.loadAgentTeamsPanel = loadAgentTeamsPanel;
  window.__agentTeamsSettingsTest = {
    state: state,
    load: loadAgentTeamsPanel,
    refresh: refreshAll,
    loadNativeDrafts: loadNativeDrafts,
    linkedNativeTeam: linkedNativeTeam,
    nativeMemberFor: nativeMemberFor,
    normalizeCandidate: normalizeCandidate,
    normalizeCatalog: normalizeCatalog,
    findCatalogModel: findCatalogModel,
    getRoleEntries: getRoleEntries,
    getEffective: getEffective,
    validateEditor: validateEditor,
    buildTeamDesired: buildTeamDesired,
    render: render
  };

  function boot() {
    bindListeners();
    window.loadAgentTeamsPanel = loadAgentTeamsPanel;
  }
  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot);
  } else {
    boot();
  }
})();
