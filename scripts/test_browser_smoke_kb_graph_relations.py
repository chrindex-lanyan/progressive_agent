"""Regression for the candidate relation row's post-click readiness gate."""

import json
import shutil
import subprocess
import unittest
from unittest.mock import Mock

from browser_smoke_kb_graph_relations import _open_existing_relation_draft


class ExistingRelationDraftTests(unittest.TestCase):
    def test_waits_for_post_click_endpoint_and_render_then_selects_exact_row(self):
        node = shutil.which('node')
        if node is None:
            self.skipTest('Node is needed to execute the browser predicate offline')
        ui = Mock()
        ui.click_with_rpc_cursor.return_value = (1, None)

        def evaluate(script, *args):
            program = r"""
              const assert=require('node:assert/strict');
              const [script,args]=JSON.parse(require('node:fs').readFileSync(0,'utf8'));
              const [cursor,id,endpoint]=args;
              const receipt={method:'kb.item.get',params:{scope:'workspace',id:endpoint},http:200,
                result:{scope:'workspace',item:{id:endpoint,revision:4}}};
              const makeRow=(relationId,uid,revision=4,to=endpoint)=>({dataset:{relationUid:uid},
                querySelector:selector=>({strong:{textContent:'已有出边 · id '+relationId},
                  '[data-relation-field="to_item_id"]':{value:to},
                  '.settings-kb-relation-base':{value:String(revision)}})[selector]});
              const current=makeRow(id,'draft-2'), other=makeRow('unrelated','draft-1');
              const evaluate=({fresh=receipt, rendered=true, rows=[other,current]}={})=>{
                // A matching but older response is always present, before the click cursor.
                const rpc=[receipt,...(fresh?[fresh]:[])];
                const document={querySelector:()=>({textContent:rendered?'已启用：状态':'已从 selected.relations 载入'}),
                  querySelectorAll:()=>rows};
                return new Function('window','document','return function(){'+script+'}')({smokeObservations:{rpc}},document)(...args);
              };
              assert.equal(cursor,1);
              assert.equal(evaluate({fresh:null}),null,'cached response cannot satisfy this click');
              assert.equal(evaluate({rendered:false}),null,'decoded reply plus equal list revision is not a completed render');
              assert.equal(evaluate({fresh:{...receipt,http:503}}),null);
              assert.equal(evaluate({fresh:{...receipt,result:{...receipt.result,scope:'global'}}}),null);
              assert.equal(evaluate({rows:[other,makeRow(id,'old',3)]}),null);
              assert.equal(evaluate({rows:[other,makeRow(id,'wrong-endpoint',4,'other-endpoint')]}),null);
              assert.equal(evaluate({rows:[other]}),null);
              assert.equal(evaluate({rows:[current,current]}),null,'ambiguous relation must not be clicked');
              process.stdout.write(JSON.stringify(evaluate()));
            """
            data = subprocess.run([node, '-e', program], input=json.dumps([script, args]),
                                  text=True, capture_output=True, timeout=5)
            self.assertEqual(data.returncode, 0, data.stderr)
            return json.loads(data.stdout)

        ui.js.side_effect = evaluate
        self.assertEqual(_open_existing_relation_draft(ui, 'relation', 'endpoint'),
                         '#settings-kb-candidate-relations-rows > li[data-relation-uid="draft-2"]')
        ui.click_with_rpc_cursor.assert_called_once_with('#settings-kb-candidate-relations-enable')
