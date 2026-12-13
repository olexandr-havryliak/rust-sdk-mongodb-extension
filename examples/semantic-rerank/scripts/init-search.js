rs.initiate({_id:"rs",members:[{_id:0,host:"mongo:27017"}]});
for (let i = 0; i < 120 && !db.hello().isWritablePrimary; i++) sleep(500);
db.getSiblingDB("admin").createUser({user:"searchReader",pwd:"local-search-demo",roles:["searchCoordinator"]});
