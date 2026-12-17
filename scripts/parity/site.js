// Test site, webhook sink, fake SearXNG (/search) and fake OpenAI (/v1, /hang/v1).
const http=require('http'),fs=require('fs'),log=process.env.HITS;fs.writeFileSync(log,'');const P='http://127.0.0.1:8099';
const pg=(t,b,h='')=>`<!doctype html><html><head><title>${t}</title>${h}</head><body><main><h1>${t}</h1><p>This is the ${t} page with enough readable text to count as real content for the scraper test.</p>${b}</main></body></html>`;
const links=['/a','/b','/private/secret','/c','/d','/e'].map(x=>`<a href="${x}">${x}</a>`).join(' ');
const json=(s,o)=>{s.setHeader('content-type','application/json');s.end(JSON.stringify(o))};
http.createServer((q,s)=>{let body='';q.on('data',d=>body+=d);q.on('end',()=>{
 const u=q.url;let ev='';if(u=='/hook'){try{ev=JSON.parse(body).type}catch{}}
 if(u.includes('chat/completions')){const b=JSON.parse(body);ev='effort='+b.reasoning_effort+' fmt='+(b.response_format?.type||'-')}
 fs.appendFileSync(log,`${Date.now()} ${q.method} ${u} ${ev} x=${q.headers['x-test']||''} lang=${q.headers['accept-language']||''}\n`);
 if(u.startsWith('/hang/'))return;
 if(u.startsWith('/v1/'))return json(s,{choices:[{message:{content:body.includes('"summary"')?'{"summary":"a short summary"}':'{"name":"Acme"}'}}],usage:{prompt_tokens:1,completion_tokens:1}});
 if(u.startsWith('/search'))return json(s,{results:[{url:P+'/a',title:'A result',content:'about a'},{url:P+'/b',title:'B result',content:'about b'}]});
 if(u=='/robots.txt')return s.end('User-agent: *\nDisallow: /private/\nSitemap: '+P+'/declared-map.xml\n');
 if(u=='/declared-map.xml'){s.setHeader('content-type','application/xml');return s.end('<?xml version="1.0"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"><url><loc>'+P+'/from-sitemap</loc></url></urlset>');}
 if(u=='/hook')return s.end('ok');
 if(u.endsWith('.xml')||u=='/favicon.ico'){s.statusCode=404;return s.end('no')}
 if(u=='/scan.pdf'){s.setHeader('content-type','application/pdf');return s.end(fs.readFileSync(__dirname+'/fx/parse-scanned.pdf'))}
 if(u=='/js'){s.setHeader('content-type','text/html');return s.end(`<!doctype html><title>js</title><body><main><h1>Script page</h1><div id="out"></div><input id="name"><button id="go" onclick="document.getElementById('typed').textContent='typed: '+document.getElementById('name').value">Go</button><p id="typed"></p></main><script>setTimeout(()=>{out.textContent='This text was rendered by script after loading the page.'},200)</script>`)}
 if(u=='/shop'){s.setHeader('content-type','text/html');return s.end(pg('Shop','<h2>Blue Kettle 2000</h2><p>The Blue Kettle 2000 boils water in two minutes. Price: $49.50. It comes with a 3 year warranty and free delivery in Poland.</p>'))}
 if(u=='/text.pdf'){s.setHeader('content-type','application/pdf');return s.end(fs.readFileSync(__dirname+'/fx/parse-text.pdf'))}
 if(u=='/sample.docx'){s.setHeader('content-type','application/vnd.openxmlformats-officedocument.wordprocessingml.document');return s.end(fs.readFileSync(__dirname+'/fx/sample.docx'))}
 if(u=='/data.json')return json(s,{a:1,b:['x']});
 if(u=='/plain.txt'){s.setHeader('content-type','text/plain');return s.end('Plain *text* file_with_underscores\nsecond line')}
 if(u=='/gone'||u=='/boom'){s.statusCode=u=='/gone'?404:500;s.setHeader('content-type','text/html');return s.end(pg(u.slice(1),''))}
 if(u=='/rich'){s.setHeader('content-type','text/html');return s.end(`<!doctype html><html lang="en"><head><title>Rich page</title><meta name="description" content="A rich page"><meta property="og:title" content="OG Rich"><meta property="og:image" content="/og.png"></head><body><nav><a href="/nav1">Nav one</a></nav><main><h1>Rich <em>page</em></h1><p>Para with <a href="/a?x=1#frag">a link</a>, <code>code_x</code> and <strong>bold</strong> text &amp; entities.</p><ul><li>One</li><li>Two<ul><li>Nested</li></ul></li></ul><ol><li>First</li><li>Second</li></ol><table><thead><tr><th>Name</th><th>Price</th></tr></thead><tbody><tr><td>Kettle</td><td>49</td></tr><tr><td>Pan | lid</td><td>20</td></tr></tbody></table><pre><code class="language-js">const a = 1;\nconsole.log(a);</code></pre><blockquote><p>Quoted words</p></blockquote><img src="/pic.png" alt="Pic"><h2>Second part</h2><p>Line one<br>Line two</p></main><footer>Footer text here</footer><script>var z=1</script></body></html>`)}
 if(u=='/redir'){s.statusCode=302;s.setHeader('location',P+'/private/secret');return s.end()}
 s.setHeader('content-type','text/html');
 if(u.startsWith('/slow'))return setTimeout(()=>s.end(pg(u.slice(1),'')),4000);
 if(u=='/slowhub')return;
 if(u=='/hub')return s.end(pg('hub',[1,2,3,4,5,6].map(i=>`<a href="/slow${i}">s</a>`).join(' ')));
 if(u=='/meta')return s.end(pg('meta','','<meta name="robots" content="index"><meta name="robots" content="follow"><meta name="viewport" content="width=1"><link rel="icon" href="/fav.png">'));
 s.end(pg(u=='/'?'home':u.slice(1),u=='/'?links:''));
})}).listen(8099,'127.0.0.1');
