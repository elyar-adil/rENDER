import React from 'react';
import {createRoot} from 'react-dom/client';
import {BrowserRouter,Link,Routes,Route,useLocation,useNavigate,useParams} from 'react-router-dom';
function Detail(){const p=useParams();return <section id="view">Detail {p.id}</section>}
function Shell(){const loc=useLocation(),nav=useNavigate();return <main id="panel" data-framework="react" data-mounted="true"><h1>Framework routing</h1><div className="controls"><Link id="home" to="/">Home</Link><Link id="detail" to="/detail/42">Detail</Link><button id="route-back" onClick={()=>nav(-1)}>Back</button><button id="route-forward" onClick={()=>nav(1)}>Forward</button></div><output id="location">{loc.pathname}{loc.search}</output><Routes><Route path="/" element={<section id="view">Home</section>}/><Route path="/detail/:id" element={<Detail/>}/></Routes></main>}
createRoot(document.getElementById('app')).render(<BrowserRouter basename="/react/router"><Shell/></BrowserRouter>);
